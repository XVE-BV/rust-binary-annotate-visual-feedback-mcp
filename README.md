# annotate: visual feedback for Claude Code

Draw a box or click an element on any web page, type what should change, and Claude Code gets your prompt with a screenshot of that area, the element's HTML, CSS selector and styles, and, when the site provides them, the file or database record it comes from.

It works on any site you can open in a browser: WordPress, Laravel, static HTML, a JavaScript dev server. It is a single Rust binary that Claude Code runs as an MCP server. No browser extension, no Node.

```
 Claude Code ──MCP (stdio)──▶ annotate (Rust)
                                 │  Chrome DevTools Protocol
                                 ▼
                      Chrome / Edge window, own profile
                      overlay: drag = area, click = element,
                      prompt box, pins (open / in progress / done)
                                 │
                      optional source hints from the site
                      (data-annotate-* attributes)
```

## Install

From the XVE marketplace, in Claude Code:

```
/plugin marketplace add XVE-BV/claude-marketplace
/plugin install annotate@xve-claude-marketplace
```

Needs Google Chrome or Microsoft Edge. Binaries are built for Windows x64, macOS (Apple silicon and Intel) and Linux (x64 and arm64).

## Use

Type `/annotate:annotate https://my-site.test` (plain `/annotate https://my-site.test` works too when no other command uses that name), or ask in your own words: "open https://my-site.test in annotate and wait for my notes". Without a URL it keeps the page that is already open, or takes the project's local site from its docs. A browser window opens on the page. Then:

| In the window | Does |
|---|---|
| **✎ Annotate** (bottom right) or **Alt+A** | Start or stop annotating |
| Drag | Select an area |
| Click | Select one element |
| Ctrl+click (repeat; Cmd+click on macOS) | Step through the elements stacked under the cursor |
| Alt+arrows, in the prompt box | Move the selection to the parent, a child or a sibling |
| Ctrl+Enter or ➤ | Send to Claude |
| 🗑 (twice) | Delete all annotations on this page |
| ⟳ | Turn live reload on or off |
| Click a pin | Open its panel: screenshot, request, where it lives in the code, and the conversation with Claude. ← → step through the page's pins |
| **✓ Looks good** / **↶ Undo**, in the panel | Accept a done change, or ask Claude to revert it |

Pin colours: blue is open, amber means Claude is working on it, purple means Claude asked you something (answer in the panel), green is done and waiting for your check, grey is approved. Pins and an open panel come back after a reload.

Claude picks annotations up as you send them (`wait_for_annotation`), makes the change, checks it with a screenshot, and marks the pin done. A reply or an Undo from the panel goes back to Claude the same way, with the whole thread.

Live reload: while the window is open, the server watches the project. A change to a stylesheet the page loads with `<link>` swaps that stylesheet in place; any other change (PHP, Blade, Twig, JS, templates, inlined or `@import`ed CSS) reloads the page. It waits as long as you are typing a prompt or reply, and changes made meanwhile land in one update. Dependency folders, caches, uploads and Laravel's `storage/` are ignored.

Undo: when Claude picks a pin up and when it marks it done, the server records the project's files as git trees (in a throwaway index; your staging area and history are untouched). On Undo, Claude gets the exact diff of its change to revert, and reverts database changes itself. Outside a git repository it reverts from its own notes.

Ping: `annotate wait` exits as soon as an annotation is open (new, a reply or an Undo), or with exit code 2 after `--timeout` seconds (default 3600). Run in the background, it tells Claude to look. `status` shows the full command for this session.

## Several agents

Several Claude Code sessions (or agents) can work through the same pins. Each session runs its own server on the project's `.annotate/` folder, and the folder keeps them apart:

- **One agent per pin.** `wait_for_annotation` claims a pin for its session with an atomic `<id>.claim` file, so two agents never get the same one. The panel shows which agent has it.
- **Replies go back to the same session.** A reply or Undo returns to the session that made the change, since it knows what it did. Another session can read the pin but can't reply to it or resolve it. Agents inside one session share its pins.
- **Stopped sessions hand over.** Every server touches `agents/<pid>` every 5 seconds. A pin whose session stopped can be taken over right away after a clean exit, or once its heartbeat has stayed the same while the observing server beat 4 times (about 20 seconds; time the machine spends asleep doesn't count). The thread records the hand-over.
- **Related pins.** When an agent picks up a pin, it gets a list of pins that may overlap: the same element or area, the same source file, or files both changes touched. It can link them with `link_annotations` (conflicts, duplicates, depends on, related). Links show in both panels, and a pin with a conflict gets a red ring until the user decides.
- **Undo with other work around.** If other pins were worked on while this one was open (by any agent, the same one included), the undo diff may hold that work too. Claude is told to revert its own lines by hand instead of reversing the diff.

Only one session can own the browser window (the profile is shared). The other sessions work from the files; the window owner picks up their claims, replies and resolves every 1.5 seconds.

The window keeps its own browser profile, so you log in to a site's admin once.

## Tools

| Tool | What it does |
|---|---|
| `open_page` | Opens a URL in the annotate window, launching it on first use |
| `wait_for_annotation` | Waits for the next annotation, reply or Undo and returns it in full, marked in progress |
| `list_annotations`, `get_annotation` | Lists, or reads one with its image. Reading claims nothing; `wait_for_annotation` hands pins out |
| `reply_annotation` | Posts in a pin's thread; as a question, the pin turns purple until the user answers |
| `resolve_annotation` | Marks one done, with a note; the user then approves or asks for an Undo. Reports pins whose changes touched the same files |
| `link_annotations` | Links two pins on both sides: conflicts, duplicates, depends_on, related (or none to unlink) |
| `delete_annotation`, `clear_annotations` | Deletes one, or in bulk by page and/or status |
| `screenshot` | WebP of an element, the visible page or the full page, without the overlay |
| `inspect` | HTML, box, styles and source hints of any element |
| `highlight` | Points an element out to the user ("this one?") |
| `set_viewport` | Mobile, tablet or desktop size, or a custom one |
| `reload_page`, `live_reload` | Reload after a change; turn live reload on or off |
| `status` | Where things are stored, what's open, counts per status, which agent holds which pin, the `annotate wait` command |

## Skills

| Skill | Where it comes from | What it does |
|---|---|---|
| `annotate` (`/annotate [url]`) | the plugin, `plugin/skills/annotate/` | The entry point: picks the page, opens it, starts the ping and waits for pins |
| `feedback-loop-skill` | the MCP server | How Claude works a pin: find the source, make the change, check it by screenshot, resolve, undo, conflicts, other agents |
| `source-hints-skill` | the MCP server | How to make a site name the file behind each element: the contract, the local-only gate, WordPress and Laravel notes |

The two served skills are the `skills/<name>/SKILL.md` files of this repo. They are compiled into the binary and offered over MCP (`skills/list`, `skills/get` and `skill://<name>/SKILL.md` resources, SEP-2640), so they always match the tools of the binary that serves them. Claude Code 2.1.331 or later lists them as skills of the server; any MCP client can read them as resources.

To add one: a `skills/<name>/SKILL.md` whose frontmatter is exactly `name` and `description` (one line, at most 250 characters), plus a row in `src/skills.rs`. The tests fail when the two disagree.

## Storage

- Annotations: `<project>/.annotate/` (one JSON and one WebP per annotation, plus `<id>.claim` while an agent has one, `agents/` heartbeats and each server's snapshot index). The folder carries its own `.gitignore`. Claude Code starts the server in the project folder. Set `ANNOTATE_DIR` to put them elsewhere.
- Browser profile with your logins: `%LOCALAPPDATA%\xve-annotate\profile` on Windows, the matching local data folder on macOS and Linux. Shared by all projects. Set `ANNOTATE_PROFILE` to use another one, for example per client.
- If an annotate server is killed (a `/mcp` reconnect does that), its window stays open; the next `open_page` takes it over.

## Source hints

A site can tell annotate where its HTML comes from, so Claude edits the right file. When annotate opens a page it sets the cookie `annotate=1` for that site, so the site can add the hints only in this window:

- `data-annotate-*` attributes on elements. annotate collects them from the selected element up to `<html>`, nearest first. Convention: `block`, `part`, `pattern`, `post`, and `source` (a project-relative path, or a description such as `database: post 12 content`).
- Page-level JSON in `<script type="application/json" id="annotate-context">`, e.g. `{"template": "...", "template_source": "...", "theme": "..."}`.

WordPress: install [Annotate Source Hints](https://github.com/XVE-BV/wordpress-plugin-annotate-source-hints), as a plugin, a must-use file or with Composer. It tags blocks with their template part, pattern file or post, and notices when a Site Editor copy in the database overrides the theme file. The [WordPress boilerplate](https://github.com/XVE-BV/wordpress-fresh-boilerplate) installs it during setup. For Laravel and other stacks there is no ready adapter yet; `source-hints-skill` tells Claude how to add the hints to a project.

## Development

```bash
cargo build --release
# copy the binary into the plugin folder (gitignored):
cp target/release/annotate.exe plugin/bin/    # Windows
cp target/release/annotate plugin/bin/annotate-darwin-arm64    # e.g. macOS on Apple silicon
claude plugin marketplace add .               # this repo is a local marketplace (annotate-dev)
claude plugin install annotate@annotate-dev
```

After rebuilding, stop the running server (it locks the binary), copy again, and reconnect it with `/mcp`.

Tooling, as in our other Rust repos:

- `rust-toolchain.toml` pins the compiler (with rustfmt and clippy) for local builds, hooks and CI.
- [lefthook](https://lefthook.dev): run `lefthook install` once after cloning. pre-commit checks `cargo fmt`; pre-push runs clippy, the tests and `cargo deny check`, one after another.
- [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (`deny.toml`): advisories and the license allow list.
- CI (`.github/workflows/ci.yml`): format, then clippy on Linux and Windows and tests on Linux, Windows and macOS, plus cargo-deny and `node --check` on `src/overlay.js` and `src/inspect.js` (the binary embeds them, so a syntax error would otherwise only show in the browser). Actions are pinned to commit SHAs; Dependabot keeps them and the crates current, and auto-merges minor and patch action bumps.
- Old-glibc check (`.github/workflows/release.yml`): the Linux binaries are static musl builds, and each one runs through `plugin/bin/annotate` in a Debian 11 container (glibc 2.31), where `annotate wait --timeout 0` must exit 2. It runs on every release and on pull requests that touch `release.yml`, the launcher or `Cargo.lock`.
- `CHANGELOG.md`: the release workflow adds the release's generated notes and commits the file to `main`.

## Release

1. Set the new version in `Cargo.toml` and run `cargo build` so `Cargo.lock` picks it up too; the release builds with `--locked` and fails on a stale lock. Commit both files.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.

The release workflow builds the five binaries, runs the Linux ones on Debian 11, attaches them to a GitHub release, force-pushes the installable plugin (with the version stamped in `plugin.json`) to the `dist` branch, and commits the release notes to `CHANGELOG.md` on `main`. The XVE marketplace installs from the `dist` branch; users get the update when the version changes. A failed run can be rerun: if the release exists, its binaries are replaced.

## Credits

The selection and live-feedback ideas draw on [Impeccable](https://github.com/pbakaus/impeccable)'s live mode (Apache-2.0) and on [Drawbridge](https://github.com/breschio/drawbridge). No code from either is included.

## License

MIT
