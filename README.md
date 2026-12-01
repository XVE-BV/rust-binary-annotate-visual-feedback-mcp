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

Ask Claude something like "open https://my-site.test in annotate and wait for my notes". A browser window opens on the page. Then:

| In the window | Does |
|---|---|
| **✎ Annotate** (bottom right) or **Alt+A** | Start or stop annotating |
| Drag | Select an area |
| Click | Select one element |
| Ctrl+click (repeat) | Step through the elements stacked under the cursor |
| Alt+arrows, in the prompt box | Move the selection to the parent, a child or a sibling |
| Ctrl+Enter or ➤ | Send to Claude |
| 🗑 (twice) | Delete all annotations on this page |

Pins mark each annotation: blue is open, amber means Claude is working on it, green is done. They come back after a reload.

Claude picks annotations up as you send them (`wait_for_annotation`), makes the change, checks it with a screenshot, and marks the pin done.

The window keeps its own browser profile, so you log in to a site's admin once.

## Tools

| Tool | What it does |
|---|---|
| `open_page` | Opens a URL in the annotate window, launching it on first use |
| `wait_for_annotation` | Waits for the next annotation and returns it in full, marked in progress |
| `list_annotations`, `get_annotation` | Lists, or reads one with its image |
| `resolve_annotation` | Marks one done, with a note |
| `delete_annotation`, `clear_annotations` | Deletes one, or in bulk by page and/or status |
| `screenshot` | WebP of an element, the visible page or the full page, without the overlay |
| `inspect` | HTML, box, styles and source hints of any element |
| `highlight` | Points an element out to the user ("this one?") |
| `set_viewport` | Mobile, tablet or desktop size, or a custom one |
| `reload_page`, `status` | Reload after a change; where things are stored and what's open |

## Storage

- Annotations: `<project>/.annotate/` (one JSON and one WebP per annotation). Claude Code starts the server in the project folder. Add `.annotate/` to `.gitignore`. Set `ANNOTATE_DIR` to put them elsewhere.
- Browser profile with your logins: `%LOCALAPPDATA%\xve-annotate\profile` on Windows, the matching local data folder on macOS and Linux. Shared by all projects.

## Source hints

A site can tell annotate where its HTML comes from, so Claude edits the right file. When annotate opens a page it sets the cookie `annotate=1` for that site, so the site can add the hints only in this window:

- `data-annotate-*` attributes on elements. annotate collects them from the selected element up to `<html>`, nearest first. Convention: `block`, `part`, `pattern`, `post`, and `source` (a project-relative path, or a description such as `database: post 12 content`).
- Page-level JSON in `<script type="application/json" id="annotate-context">`, e.g. `{"template": "...", "template_source": "...", "theme": "..."}`.

WordPress: [`local-annotate.php`](https://github.com/XVE-BV/wordpress-fresh-boilerplate/blob/main/public/wp-content/mu-plugins/local-annotate.php) in the WordPress boilerplate tags blocks with their template part, pattern file or post, and notices when a Site Editor copy in the database overrides the theme file. A Laravel adapter (route, controller, Blade views, Livewire components) is planned.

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
- CI (`.github/workflows/ci.yml`): format, then clippy and tests on Linux, Windows and macOS, plus cargo-deny. Actions are pinned to commit SHAs; Dependabot keeps them and the crates current, and auto-merges minor and patch action bumps.
- `CHANGELOG.md` gets each release's notes automatically.

## Release

1. Set the new version in `Cargo.toml`, commit.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.

The release workflow builds the five binaries, attaches them to a GitHub release, and force-pushes the installable plugin (with the version stamped in `plugin.json`) to the `dist` branch. The XVE marketplace installs from that branch; users get the update when the version changes.

## Credits

The selection and live-feedback ideas draw on [Impeccable](https://github.com/pbakaus/impeccable)'s live mode (Apache-2.0) and on [Drawbridge](https://github.com/breschio/drawbridge). No code from either is included.

## License

MIT
