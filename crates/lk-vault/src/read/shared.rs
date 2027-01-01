//! Transport for the bytes kept during one native workflow turn.
//! Control frames are length-prefixed JSON. Hit and fill payloads carry exactly
//! the raw byte count in the admitted stamp.

use super::{Admission, FileStamp, Fill, Kept, PageText, ReadControl, VaultError};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const VERSION: u8 = 2;
const MAX_FRAME: usize = 64 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_millis(5);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<T> {
    version: u8,
    message: T,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Kind {
    Page,
    File,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    kind: Kind,
    path: Vec<u8>,
    stamp: FileStamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Lookup(Lookup),
    Finish { id: u64, keep: bool },
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Hit,
    Fill(u64),
    Retry,
    Bypass,
}

#[derive(Serialize, Deserialize)]
enum Finish {
    SendBytes,
    Done,
}

fn protocol_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn frame_length(length: u32) -> io::Result<usize> {
    let length = length as usize;
    if length > MAX_FRAME {
        Err(protocol_error("turn read store frame exceeds its limit"))
    } else {
        Ok(length)
    }
}

fn encode<T: Serialize>(message: T) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&Frame {
        version: VERSION,
        message,
    })
    .map_err(protocol_error)?;
    frame_length(bytes.len().try_into().map_err(protocol_error)?)?;
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    let frame: Frame<T> = serde_json::from_slice(bytes).map_err(protocol_error)?;
    if frame.version != VERSION {
        return Err(protocol_error("unsupported turn read store version"));
    }
    Ok(frame.message)
}

fn send<T: Serialize>(socket: &mut impl Write, value: T) -> io::Result<()> {
    let bytes = encode(value)?;
    socket.write_all(&(bytes.len() as u32).to_be_bytes())?;
    socket.write_all(&bytes)
}

fn receive<T: DeserializeOwned>(socket: &mut impl Read) -> io::Result<T> {
    let mut prefix = [0; 4];
    socket.read_exact(&mut prefix)?;
    let mut bytes = vec![0; frame_length(u32::from_be_bytes(prefix))?];
    socket.read_exact(&mut bytes)?;
    decode(&bytes)
}

async fn send_async<T: Serialize>(socket: &mut tokio::net::UnixStream, value: T) -> io::Result<()> {
    let bytes = encode(value)?;
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await
}

async fn receive_async<T: DeserializeOwned>(socket: &mut tokio::net::UnixStream) -> io::Result<T> {
    let mut prefix = [0; 4];
    prefix[0] = socket.read_u8().await?;
    tokio::time::timeout(SOCKET_TIMEOUT, async {
        socket.read_exact(&mut prefix[1..]).await?;
        let mut bytes = vec![0; frame_length(u32::from_be_bytes(prefix))?];
        socket.read_exact(&mut bytes).await?;
        decode(&bytes)
    })
    .await?
}

#[derive(Debug)]
pub(super) struct Client {
    root: PathBuf,
    socket: Mutex<SocketState>,
    available: Condvar,
}

#[derive(Debug)]
enum SocketState {
    Ready(UnixStream),
    Busy,
    Closed,
}

struct SocketExchange<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
    sent: bool,
}

impl SocketExchange<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
    }
}

impl Read for SocketExchange<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(self.remaining()?.max(Duration::from_micros(1))))?;
        self.stream.read(buf)
    }
}

impl Write for SocketExchange<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(self.remaining()?.max(Duration::from_micros(1))))?;
        let written = self.stream.write(buf)?;
        self.sent |= written != 0;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

enum Reply {
    Hit(Vec<u8>),
    Fill(u64),
    Retry,
    Bypass,
}

impl Client {
    fn exchange<T>(
        &self,
        dispatch_deadline: Instant,
        transaction: impl FnOnce(&mut SocketExchange<'_>) -> io::Result<T>,
    ) -> Option<T> {
        let state = self.socket.lock().expect("turn read store client");
        let remaining = dispatch_deadline.checked_duration_since(Instant::now())?;
        let (mut state, _) = self
            .available
            .wait_timeout_while(state, remaining, |state| matches!(state, SocketState::Busy))
            .expect("turn read store client");
        if Instant::now() >= dispatch_deadline || !matches!(*state, SocketState::Ready(_)) {
            return None;
        }
        let SocketState::Ready(mut stream) = std::mem::replace(&mut *state, SocketState::Busy)
        else {
            unreachable!("socket checked under its lock");
        };
        drop(state);
        let mut socket = SocketExchange {
            stream: &mut stream,
            deadline: Instant::now() + SOCKET_TIMEOUT,
            sent: false,
        };
        let result = transaction(&mut socket);
        let sent = socket.sent;
        let mut state = self.socket.lock().expect("turn read store client");
        let answer = match result {
            Ok(answer) => {
                *state = SocketState::Ready(stream);
                Some(answer)
            }
            Err(error)
                if !sent
                    && matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
            {
                *state = SocketState::Ready(stream);
                None
            }
            Err(error) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                *state = SocketState::Closed;
                tracing::debug!(%error, "turn read store unavailable, reading the vault");
                None
            }
        };
        self.available.notify_all();
        answer
    }

    pub(super) fn read<T: AsRef<[u8]>>(
        &self,
        control: &ReadControl,
        path: &Path,
        kind: Kind,
        content: impl FnOnce(Vec<u8>) -> Result<Arc<T>, VaultError>,
    ) -> Result<Option<(Arc<T>, bool)>, VaultError> {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            control.check()?;
            return Ok(None);
        };
        if !is_relative_file(relative) {
            control.check()?;
            return Ok(None);
        }
        let relative = relative.as_os_str().as_bytes().to_vec();
        let budget = match kind {
            Kind::Page => super::PAGE_BUDGET,
            Kind::File => super::FILE_BUDGET,
        };
        let dispatch_deadline = Instant::now() + SOCKET_TIMEOUT;
        loop {
            control.check()?;
            if Instant::now() >= dispatch_deadline {
                return Ok(None);
            }
            let Some(stamp) = FileStamp::of(path).filter(|stamp| stamp.length <= budget as u64)
            else {
                return Ok(None);
            };
            let reply = self.exchange(dispatch_deadline, |socket| {
                send(
                    socket,
                    Request::Lookup(Lookup {
                        kind,
                        path: relative.clone(),
                        stamp,
                    }),
                )?;
                match receive(socket)? {
                    Answer::Hit => {
                        let mut bytes = vec![0; stamp.length as usize];
                        socket.read_exact(&mut bytes)?;
                        Ok(Reply::Hit(bytes))
                    }
                    Answer::Fill(id) => Ok(Reply::Fill(id)),
                    Answer::Retry => Ok(Reply::Retry),
                    Answer::Bypass => Ok(Reply::Bypass),
                }
            });
            control.check()?;
            match reply {
                Some(Reply::Hit(bytes)) if FileStamp::of(path) == Some(stamp) => {
                    return Ok(Some((content(bytes)?, true)));
                }
                Some(Reply::Hit(_)) => {}
                Some(Reply::Fill(id)) => {
                    // The socket is available while this reader waits on the filesystem.
                    let read = control
                        .read_stamped(path, stamp)
                        .map(|read| read.filter(|_| FileStamp::of(path) == Some(stamp)));
                    let keep = read
                        .as_ref()
                        .ok()
                        .and_then(Option::as_deref)
                        .filter(|bytes| {
                            !matches!(kind, Kind::Page) || std::str::from_utf8(bytes).is_ok()
                        });
                    self.finish(id, keep);
                    control.check()?;
                    return read?.map(|bytes| Ok((content(bytes)?, false))).transpose();
                }
                Some(Reply::Retry) => {
                    std::thread::sleep(
                        RETRY_DELAY
                            .min(dispatch_deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Some(Reply::Bypass) | None => return Ok(None),
            }
        }
    }

    fn finish(&self, id: u64, bytes: Option<&[u8]>) {
        self.exchange(Instant::now() + SOCKET_TIMEOUT, |socket| {
            send(
                socket,
                Request::Finish {
                    id,
                    keep: bytes.is_some(),
                },
            )?;
            match (receive(socket)?, bytes) {
                (Finish::SendBytes, Some(bytes)) => {
                    socket.deadline = Instant::now() + SOCKET_TIMEOUT;
                    socket.write_all(bytes)
                }
                (Finish::Done, _) => Ok(()),
                (Finish::SendBytes, None) => {
                    Err(protocol_error("turn store requested abandoned bytes"))
                }
            }
        });
    }
}

fn is_relative_file(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

impl ReadControl {
    /// Use the supervisor's stores for eligible reads below the pinned physical root.
    pub fn with_turn_store(mut self, root: PathBuf, stream: UnixStream) -> Self {
        self.remote = Some(Arc::new(Client {
            root,
            socket: Mutex::new(SocketState::Ready(stream)),
            available: Condvar::new(),
        }));
        self.derived = Some(Arc::default());
        self
    }

    /// Serve cached bytes only. The child performs all filesystem validation and fills.
    pub async fn serve_turn_store(
        &self,
        root: &Path,
        mut socket: tokio::net::UnixStream,
    ) -> io::Result<()> {
        let mut pending = HashMap::new();
        let mut next_id = 0;
        loop {
            let request = match expire_while(&mut pending, receive_async(&mut socket)).await {
                Ok(request) => request,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            };
            match request {
                Request::Lookup(Lookup { kind, path, stamp }) => {
                    let relative = Path::new(std::ffi::OsStr::from_bytes(&path));
                    if !is_relative_file(relative) {
                        return Err(protocol_error("invalid turn read store path"));
                    }
                    let path = root.join(relative);
                    match kind {
                        Kind::Page => {
                            offer(
                                &mut socket,
                                self.page_texts.as_deref(),
                                &path,
                                stamp,
                                &mut pending,
                                &mut next_id,
                                PendingFill::Page,
                            )
                            .await?;
                        }
                        Kind::File => {
                            offer(
                                &mut socket,
                                self.file_bytes.as_deref(),
                                &path,
                                stamp,
                                &mut pending,
                                &mut next_id,
                                PendingFill::File,
                            )
                            .await?;
                        }
                    }
                }
                Request::Finish { id, keep } => {
                    if let Some(mut fill) = pending.remove(&id).filter(|_| keep)
                        && let Some(deadline) = fill.begin_upload(SOCKET_TIMEOUT)
                    {
                        let upload = async {
                            send_async(&mut socket, Finish::SendBytes).await?;
                            fill.receive(&mut socket).await
                        };
                        expire_while(
                            &mut pending,
                            tokio::time::timeout_at(deadline.into(), upload),
                        )
                        .await??;
                    } else {
                        let declined = send_async(&mut socket, Finish::Done);
                        expire_while(&mut pending, tokio::time::timeout(SOCKET_TIMEOUT, declined))
                            .await??;
                    }
                }
            }
        }
    }
}

enum PendingFill<'a> {
    Page(Fill<'a, PageText>),
    File(Fill<'a, Vec<u8>>),
}

impl PendingFill<'_> {
    fn reservation_deadline(&self) -> Instant {
        match self {
            Self::Page(fill) => fill.deadline.at(),
            Self::File(fill) => fill.deadline.at(),
        }
    }

    fn begin_upload(&mut self, timeout: Duration) -> Option<Instant> {
        match self {
            Self::Page(fill) => fill.begin_upload(timeout),
            Self::File(fill) => fill.begin_upload(timeout),
        }
    }

    async fn receive(self, socket: &mut tokio::net::UnixStream) -> io::Result<()> {
        let length = match &self {
            Self::Page(fill) => fill.length,
            Self::File(fill) => fill.length,
        };
        let mut bytes = vec![0; length];
        socket.read_exact(&mut bytes).await?;
        match self {
            Self::Page(fill) => fill.publish(PageText::from_bytes(bytes).map_err(protocol_error)?),
            Self::File(fill) => fill.publish(Arc::new(bytes)),
        }
        Ok(())
    }
}

async fn expire_while<T>(
    pending: &mut HashMap<u64, PendingFill<'_>>,
    operation: impl Future<Output = T>,
) -> T {
    tokio::pin!(operation);
    loop {
        let now = Instant::now();
        pending.retain(|_, fill| fill.reservation_deadline() > now);
        let Some(deadline) = pending
            .values()
            .map(PendingFill::reservation_deadline)
            .min()
        else {
            return operation.await;
        };
        tokio::select! {
            result = &mut operation => return result,
            _ = tokio::time::sleep_until(deadline.into()) => {}
        }
    }
}

async fn offer<'a, T: AsRef<[u8]>>(
    socket: &mut tokio::net::UnixStream,
    cache: Option<&'a Kept<T>>,
    path: &Path,
    stamp: FileStamp,
    pending: &mut HashMap<u64, PendingFill<'a>>,
    next_id: &mut u64,
    wrap: impl FnOnce(Fill<'a, T>) -> PendingFill<'a>,
) -> io::Result<()> {
    let (answer, body) = match cache.map_or(Admission::Bypass, |cache| cache.admit(path, stamp)) {
        Admission::Hit(value) => (Answer::Hit, Some(value)),
        Admission::Pending(_) => (Answer::Retry, None),
        Admission::Bypass => (Answer::Bypass, None),
        Admission::Fill(fill) => {
            let id = *next_id;
            *next_id += 1;
            pending.insert(id, wrap(fill));
            (Answer::Fill(id), None)
        }
    };
    let respond = async {
        send_async(socket, answer).await?;
        if let Some(value) = body {
            socket.write_all((*value).as_ref()).await?;
        }
        Ok(())
    };
    expire_while(pending, tokio::time::timeout(SOCKET_TIMEOUT, respond)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each connection gets its own server future, just as supervised children would.
    async fn connect(
        owner: &ReadControl,
        root: &Path,
    ) -> (UnixStream, tokio::task::JoinHandle<io::Result<()>>) {
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        server.set_nonblocking(true).unwrap();
        let server = tokio::net::UnixStream::from_std(server).unwrap();
        let owner = owner.clone();
        let root = root.to_path_buf();
        let task = tokio::spawn(async move { owner.serve_turn_store(&root, server).await });
        (client, task)
    }

    fn page_lookup(path: &Path) -> Request {
        Request::Lookup(Lookup {
            kind: Kind::Page,
            path: path.file_name().unwrap().as_bytes().to_vec(),
            stamp: FileStamp::of(path).unwrap(),
        })
    }

    fn reserve(socket: &mut UnixStream, request: &Request) -> u64 {
        send(socket, request).unwrap();
        let Answer::Fill(id) = receive(socket).unwrap() else {
            panic!("expected a fill reservation");
        };
        id
    }

    fn supply(socket: &mut UnixStream, id: u64, bytes: &[u8]) {
        send(socket, Request::Finish { id, keep: true }).unwrap();
        assert!(matches!(receive(socket).unwrap(), Finish::SendBytes));
        socket.write_all(bytes).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_stays_open_and_a_partial_frame_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "kept").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        owner.page_text(&path).unwrap();
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let serving = owner.serve_turn_store(dir.path(), server);
        tokio::pin!(serving);

        tokio::select! {
            result = &mut serving => panic!("idle store stopped serving: {result:?}"),
            _ = tokio::time::sleep(SOCKET_TIMEOUT * 2) => {}
        }
        let read_hit = async {
            send_async(&mut client, page_lookup(&path)).await.unwrap();
            assert!(matches!(
                receive_async(&mut client).await.unwrap(),
                Answer::Hit
            ));
            let mut body = [0; 4];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"kept");
        };
        tokio::select! {
            result = &mut serving => panic!("store stopped before serving the hit: {result:?}"),
            result = tokio::time::timeout(SOCKET_TIMEOUT, read_hit) => result.unwrap(),
        }

        client.write_u8(0).await.unwrap();
        assert_eq!(serving.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn an_accepted_upload_completes_after_reservation_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        let other = dir.path().join("other.md");
        std::fs::write(&path, "current").unwrap();
        std::fs::write(&other, "another").unwrap();
        let mut pages = Kept::new(Duration::ZERO, b"current".len());
        pages.fill_timeout = Duration::from_secs(1);
        let owner = ReadControl {
            page_texts: Some(Arc::new(pages)),
            ..ReadControl::default()
        };
        let cache = owner.page_texts.as_ref().unwrap();
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();

        let upload = async move {
            send_async(&mut client, page_lookup(&path)).await.unwrap();
            let Answer::Fill(id) = receive_async(&mut client).await.unwrap() else {
                panic!("expected a fill reservation");
            };
            let reservation_end = cache
                .entries
                .lock()
                .unwrap()
                .filling
                .values()
                .next()
                .unwrap()
                .deadline
                .at();

            tokio::time::sleep_until((reservation_end - Duration::from_millis(300)).into()).await;
            send_async(&mut client, Request::Finish { id, keep: true })
                .await
                .unwrap();
            assert!(matches!(
                receive_async(&mut client).await.unwrap(),
                Finish::SendBytes
            ));
            tokio::time::sleep_until((reservation_end + Duration::from_millis(20)).into()).await;

            assert!(matches!(
                cache.admit(&other, FileStamp::of(&other).unwrap()),
                Admission::Bypass
            ));
            client.write_all(b"current").await.unwrap();
            send_async(&mut client, page_lookup(&path)).await.unwrap();
            assert!(matches!(
                receive_async(&mut client).await.unwrap(),
                Answer::Hit
            ));
            let mut body = [0; 7];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"current");
        };
        let (upload, serving) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), upload),
            owner.serve_turn_store(dir.path(), server)
        );
        upload.unwrap();
        serving.unwrap();
    }

    #[tokio::test]
    async fn child_reuses_a_kept_page_without_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "vault text").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        assert!(!owner.page_text(&path).unwrap().1);
        let (socket, server) = connect(&owner, dir.path()).await;
        let child = ReadControl::default().with_turn_store(dir.path().to_path_buf(), socket);
        tokio::task::spawn_blocking(move || {
            let opens = super::super::TEST_FILE_OPENS.with(std::cell::Cell::get);
            assert_eq!(child.page_text(&path).unwrap(), ("vault text".into(), true));
            assert_eq!(
                super::super::TEST_FILE_OPENS.with(std::cell::Cell::get),
                opens
            );
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_expired_lookup_leaves_the_socket_available_for_the_next_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "kept").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        owner.page_text(&path).unwrap();
        let (socket, server) = connect(&owner, dir.path()).await;
        let child = ReadControl::default().with_turn_store(dir.path().to_path_buf(), socket);

        tokio::task::spawn_blocking(move || {
            let client = child.remote.as_ref().unwrap();
            let mut dispatched = false;
            let expired = Instant::now() - Duration::from_secs(1);
            let answer = client.exchange(expired, |socket| {
                dispatched = true;
                send(socket, page_lookup(&path))?;
                receive::<Answer>(socket)
            });
            assert!(answer.is_none());
            assert_eq!(child.page_text(&path).unwrap(), ("kept".into(), true));
            assert!(!dispatched, "an expired lookup must not take the socket");
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_timeout_keeps_the_socket_only_if_no_bytes_were_sent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "kept").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        owner.page_text(&path).unwrap();
        let (socket, server) = connect(&owner, dir.path()).await;
        let child = ReadControl::default().with_turn_store(dir.path().to_path_buf(), socket);

        tokio::task::spawn_blocking(move || {
            let client = child.remote.as_ref().unwrap();
            let dispatch_deadline = Instant::now() + Duration::from_secs(10);
            let mut io_deadline = None;
            let answer = client.exchange(dispatch_deadline, |socket| {
                io_deadline = Some(socket.deadline);
                socket.deadline = Instant::now();
                send(socket, page_lookup(&path))?;
                receive::<Answer>(socket)
            });
            assert!(answer.is_none());
            assert_eq!(child.page_text(&path).unwrap(), ("kept".into(), true));
            assert!(io_deadline.unwrap() > dispatch_deadline);

            let answer = client.exchange(Instant::now() + SOCKET_TIMEOUT, |socket| {
                socket.write_all(&[0])?;
                socket.deadline = Instant::now();
                socket.write_all(&[0; 3])
            });
            assert!(answer.is_none());
            assert_eq!(child.page_text(&path).unwrap(), ("kept".into(), false));
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_changed_stamp_forces_the_child_to_fill_current_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "before").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        owner.page_text(&path).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = dir.path().join("replace.md");
        std::fs::write(&replacement, "edited").unwrap();
        std::fs::File::open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let (socket, server) = connect(&owner, dir.path()).await;
        let child = ReadControl::default().with_turn_store(dir.path().to_path_buf(), socket);
        let captured = path.clone();
        tokio::task::spawn_blocking(move || {
            let opens = super::super::TEST_FILE_OPENS.with(std::cell::Cell::get);
            assert_eq!(
                child.page_text(&captured).unwrap(),
                ("edited".into(), false)
            );
            assert_eq!(
                super::super::TEST_FILE_OPENS.with(std::cell::Cell::get),
                opens + 1
            );
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(owner.page_text(&path).unwrap(), ("edited".into(), true));
    }

    #[tokio::test]
    async fn the_child_rechecks_the_stamp_after_receiving_a_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "before").unwrap();
        let (child, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        child
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let source = path.clone();
        let server = tokio::task::spawn_blocking(move || {
            let Request::Lookup(first) = receive(&mut server).unwrap() else {
                panic!("expected a lookup");
            };
            std::fs::write(&source, "edited").unwrap();
            send(&mut server, Answer::Hit).unwrap();
            server.write_all(b"before").unwrap();
            let Request::Lookup(next) = receive(&mut server).unwrap() else {
                panic!("expected a lookup");
            };
            assert_ne!(first.stamp, next.stamp);
            send(&mut server, Answer::Fill(0)).unwrap();
            assert!(matches!(
                receive(&mut server).unwrap(),
                Request::Finish { id: 0, keep: true }
            ));
            send(&mut server, Finish::SendBytes).unwrap();
            let mut body = [0; 6];
            server.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"edited");
        });
        let child = ReadControl::default().with_turn_store(dir.path().to_path_buf(), child);
        tokio::task::spawn_blocking(move || {
            assert_eq!(child.page_text(&path).unwrap(), ("edited".into(), false));
        })
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_disconnected_child_releases_its_fill_for_a_waiting_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "current").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        let (mut first, first_server) = connect(&owner, dir.path()).await;
        let (mut second, second_server) = connect(&owner, dir.path()).await;
        let request = page_lookup(&path);
        let request = tokio::task::spawn_blocking(move || {
            reserve(&mut first, &request);
            send(&mut second, &request).unwrap();
            assert!(matches!(receive(&mut second).unwrap(), Answer::Retry));
            (second, request)
        })
        .await
        .unwrap();
        first_server.await.unwrap().unwrap();
        tokio::task::spawn_blocking(move || {
            let (mut second, request) = request;
            let id = reserve(&mut second, &request);
            supply(&mut second, id, b"current");
        })
        .await
        .unwrap();
        second_server.await.unwrap().unwrap();
        assert!(
            owner
                .kept_page_text(&dir.path().join("page.md"))
                .unwrap()
                .unwrap()
                .1
        );
    }

    #[tokio::test]
    async fn a_stalled_fill_releases_its_reservation_while_connected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "current").unwrap();
        let mut owner = ReadControl::default().with_immediate_page_reuse();
        Arc::get_mut(owner.page_texts.as_mut().unwrap())
            .unwrap()
            .fill_timeout = Duration::from_millis(200);
        let (mut client, server) = connect(&owner, dir.path()).await;
        let request = page_lookup(&path);
        let (mut client, expired, request) = tokio::task::spawn_blocking(move || {
            let id = reserve(&mut client, &request);
            (client, id, request)
        })
        .await
        .unwrap();

        let cache = owner.page_texts.as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while cache.entries.lock().unwrap().bytes != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stalled fill still occupies the store");

        tokio::task::spawn_blocking(move || {
            let current = reserve(&mut client, &request);
            send(
                &mut client,
                Request::Finish {
                    id: expired,
                    keep: true,
                },
            )
            .unwrap();
            assert!(matches!(receive(&mut client).unwrap(), Finish::Done));
            supply(&mut client, current, b"current");
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(owner.page_text(&path).unwrap(), ("current".into(), true));
    }

    #[tokio::test]
    async fn a_fill_for_an_old_stamp_does_not_block_the_new_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        std::fs::write(&path, "before").unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        let (mut client, server) = connect(&owner, dir.path()).await;
        let edited = path.clone();
        tokio::task::spawn_blocking(move || {
            let original = page_lookup(&edited);
            let old = reserve(&mut client, &original);
            std::fs::write(&edited, "changed").unwrap();
            let current = reserve(&mut client, &page_lookup(&edited));
            assert_ne!(current, old);
            supply(&mut client, current, b"changed");
            supply(&mut client, old, b"before");
        })
        .await
        .unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(owner.page_text(&path).unwrap(), ("changed".into(), true));
    }

    #[tokio::test]
    async fn framing_refuses_an_oversized_message() {
        let dir = tempfile::tempdir().unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        let (mut client, server) = connect(&owner, dir.path()).await;
        client
            .write_all(&((MAX_FRAME as u32 + 1).to_be_bytes()))
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("frame exceeds its limit"));
    }

    #[tokio::test]
    async fn framing_refuses_a_wrong_version_message() {
        let dir = tempfile::tempdir().unwrap();
        let owner = ReadControl::default().with_immediate_page_reuse();
        let (mut client, server) = connect(&owner, dir.path()).await;
        let path = dir.path().join("page.md");
        std::fs::write(&path, "abc").unwrap();
        let message = serde_json::to_vec(&Frame {
            version: VERSION + 1,
            message: Request::Lookup(Lookup {
                kind: Kind::Page,
                path: b"page.md".to_vec(),
                stamp: FileStamp::of(&path).unwrap(),
            }),
        })
        .unwrap();
        client
            .write_all(&(message.len() as u32).to_be_bytes())
            .unwrap();
        client.write_all(&message).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported turn read store version")
        );
    }
}
