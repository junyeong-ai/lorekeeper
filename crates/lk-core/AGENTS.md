# lk-core

- Parse YAML only with `yaml::from_str`. Any other entry point reads `on` as a boolean and expands `<<`, and
  its error can print a snippet of the config.
- A new config key is semantic by default: an operator who sets or changes it abandons unfinished paid
  work. If the key only paces or selects work, exclude it in `work_policy_revision` and extend its test.
- Never identify a page or evidence by `path_slug` or a slugified name: `Bad_Name.md` and `bad-name.md`
  collapse into one.
- Every stored format is frozen, the current one included: page-only citation JSON, semantic-ranges v1 to v3
  with their part sizes (`INSPECTION_CHARACTERS`, `GROUP_PARTS`), manual-bundle v1 and v2, RSS payload v1,
  `EventId`. Add a version and never edit one: stored originals, Work and citations stop verifying, and only
  some versions have a pinned test.
- Parse Markdown through `markdown::MarkdownInput`, whose ranges index the original bytes. Direct
  `pulldown_cmark` slices the wrong bytes of bare-CR text, and LF-only tests still pass.
- Try every suffix candidate with `publish_exclusive`. Testing for existence and then writing can race and
  overwrite an original.
