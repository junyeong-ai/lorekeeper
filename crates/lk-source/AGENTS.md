# lk-source

## Adapters

- A new adapter paginates through `paging::page_step`, counts with `require_any_observation`, and never
  returns an empty success when every attempt failed: `lore health` would report a dead source as fresh.
- Implement `observe`, and return `Partial` whenever an item, page or feed was skipped, capped or unreadable.
  Only `Partial` keeps a short fetch from replacing the daily page, and `Observed` marks the day as never to
  be fetched again.
- Read document text as `fetch::read_capped` and `drive::read_content` do: a size cap while streaming, the
  declared charset, and an error on malformed bytes. `Response::text` publishes replacement characters
  silently.
- `collection_identity` returns what the provider reports on a fresh request, or `None`; never a configured
  name, token hash or cached principal. A wrong identity proves coverage for the wrong account, and the
  missing days are never fetched again.
- Frame RSS entry identity with `RssEntryIdentity`, never by joining strings, or past event IDs and
  selectors stop matching.
- Changing what `observation_revision` hashes needs a new scheme name. v1 evidence keeps its body-relative
  locations.
- A nodex history row, or absence from its inventory, never authorizes deleting vault evidence: a retired
  path can be reused.

## Credentials

- Do not wrap the exchange of a rotating refresh token in `send_with_retry`, and persist the successor
  before using the access token. A retry after a lost response can spend the grant, and only a person can
  authorize again.
- An unreadable or malformed credential store fails. Never reset it, and report only its location.

## Inbox

- The inbox may not be the vault root or an ancestor of it, nor overlap a managed directory or `.lorekeeper`,
  or ingest archives vault pages.
- Retire an entry only from bytes captured and still unchanged, after publication, with complete dependency
  reach. Never remove attachments: the inbox can hold the only copy.

## Decoders

- Ingestion never installs a runtime or downloads a model, not even as a fallback.
- Never forward decoder stderr or parser messages: they can hold document text.
- Rust owns every decoder process in the caller's group. Workers spawn no helpers, detach from nothing and
  serve no HTTP, or an orphan survives cancellation.
- A decoder or dependency change updates lock, requirements and package protocol together. Run the ignored
  real-runtime tests by hand: CI skips them, so a broken decoder merges green.
- Remove a cache claim or an empty namespace only under the namespace lock. Unlinked outside it, two
  processes can hold "the same" lock.
