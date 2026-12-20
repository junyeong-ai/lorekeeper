# lk-dist

- A user-level deploy sweeps only the directories of carried skills, the templates directory and retired
  skills named in `deployed-skills`. Delete nothing at project level, and never sweep a config or skill root:
  it holds the user's own files.
- Installer hints also serve older pinned releases, so do not name a file only this release carries.
