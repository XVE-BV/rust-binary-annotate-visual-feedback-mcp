# annotate: visual feedback for Claude Code

Point at something on a web page and say what should change. You draw a box or click an element, type the request, and Claude Code gets it with a screenshot of that spot, the element's HTML, selector and styles, and the file or database record it comes from when the site says so. Claude makes the change, checks it with a screenshot, and you accept it or press Undo.

It works on any site you can open in a browser: WordPress, Laravel, static HTML, a JavaScript dev server. annotate is one Rust binary that Claude Code runs as an MCP server, with no browser extension and no Node.

```
 Claude Code ──MCP (stdio)──▶ annotate (Rust binary)
                                 │  Chrome DevTools Protocol
                                 ▼
                      Chromium browser window, its own profile
                      overlay in an isolated world: draw, click,
                      prompt, pins, a panel per pin
                                 │
                      optional source hints from the site
                      (data-annotate-* attributes)
```

## Install

In Claude Code (the plugin is called `frontend`; annotate is its first tool):

```
/plugin marketplace add XVE-BV/claude-marketplace
/plugin install frontend@xve-claude-marketplace
```

You need a Chromium-based browser. annotate looks for Google Chrome, Microsoft Edge, Chromium and Brave, in that order, and takes the first one it finds. With none of them installed it uses your system's default browser when that is another build of one of those four, Vivaldi or Opera. Any other default (Firefox, Safari, Arc, Dia) is left alone. To use another one, set `ANNOTATE_BROWSER` to its executable (on macOS the file inside the app, such as `/Applications/Chromium.app/Contents/MacOS/Chromium`). Vivaldi and Opera are untested: annotate needs a browser that opens a window with its own profile next to the one you already have open, and that speaks the Chrome DevTools Protocol. A default or named browser that starts without annotate's profile is closed again and reported, so your own tabs are never touched. annotate doesn't download a browser itself: when it finds none, Claude offers to install Chrome with `winget` or `brew` and does so once you say yes.

Dia and Arc were tried on GitHub's macOS and Windows runners in December 2026. Neither works out of the box:

- **Dia** (1.60.1 on macOS, 1.9.0 on Windows) starts on annotate's profile and answers over DevTools, but a new profile shows only Dia's sign-in page (seen on macOS; the Windows run stops at the same point). Until you have signed in there, a page has no visible area and a screenshot ends in `Request timed out.` What happens after signing in is untested, so annotate doesn't pick Dia by itself; you can name it with `ANNOTATE_BROWSER`. On Windows Dia is a packaged app. Name the `Dia.exe` in the folder that `(Get-AppxPackage TheBrowserCompany.Dia).InstallLocation` prints: the `Dia.exe` alias under `WindowsApps` fails with `The file cannot be accessed by the system. (os error 1920)`. The folder's name carries the version, so it changes when Dia updates.
- **Arc** (1.176.1 on macOS, 1.135.0 on Windows), which Dia replaces, opens your own Arc profile whatever profile annotate asks for. annotate refuses it and closes it again.

Binaries are built for Windows x64, macOS (Apple silicon and Intel) and Linux (x64 and arm64). The Linux ones are static, so they also run on older distributions (tested on Debian 11).

## Use

Type `/frontend:annotate https://my-site.test`, or ask in your own words ("open my-site.test in annotate"). Plain `/annotate` works too when no other command uses that name. Without a URL, annotate keeps the page that is already open, or takes the project's local site from its docs.

A browser window opens on the page:

| In the window | Does |
|---|---|
| **✎ Annotate** (bottom right) or **Alt+A** (Option+A on macOS) | Start or stop annotating |
| Drag | Select an area |
| Click | Select one element |
| Ctrl+click, repeated (Cmd+click on macOS) | Step through the elements stacked under the cursor |
| Alt+arrows, in the prompt box | Move the selection to the parent, a child or a sibling |
| Ctrl+Enter or ➤ | Send to Claude |
| 💬 with a count | The pins that need you: Claude asked you something, or finished a change for you to check. A click opens the first, questions first |
| Click a pin | Open its panel: the screenshot, the request, where it lives in the code, the conversation. ← → step through the page's pins |
| **✓ Looks good** / **↶ Undo** in the panel | Accept a finished change, or ask Claude to revert it |
| ⟳ | Live reload on or off |
| 🗑, twice | Delete all annotations on this page |

Pins: blue is open, amber means Claude is on it, purple means Claude asked you something (answer in the panel), green is done and waiting for your check, grey is approved. Pins follow their element while the page scrolls, and pins and an open panel come back after a reload.

**The loop.** Claude picks annotations up as you send them, makes the change, checks it with a screenshot and marks the pin done. A reply or an Undo in the panel goes back to Claude the same way. Claude gets the whole pin once; a later reply or Undo brings only the messages added since, without the screenshot, HTML and styles again, so a long thread doesn't cost more with every reply. Your request and replies show ✓ once saved and ✓✓ once Claude has picked them up. If you reply while Claude is still working, it can't mark the pin done until it has read your reply.

**Live reload.** While the window is open, the server watches the project. A changed stylesheet that the page loads with `<link>` is swapped in place; any other change (PHP, Blade, Twig, JS, templates, inlined or `@import`ed CSS) reloads the page. A reload waits as long as you are typing a prompt or reply, and changes made in the meantime land in one update. Dependency folders, caches, uploads and Laravel's `storage/` are ignored.

**Undo.** Each time Claude picks a pin up and marks it done, the server records the project's files as git trees, in a private index, so your staging area and history are untouched. On Undo, Claude gets the exact diff of each stretch of work on that pin, newest first; whatever changed between two stretches (your own commit, another pin) is in none of them. If other pins were worked on during a stretch, by any agent, its diff may hold their work too, and Claude is told to revert only its own lines. Database changes and changes outside git (a nested repository, an ignored path) are reverted from Claude's own notes.

**Ping.** `annotate wait` exits as soon as there is something for this session: a new annotation, a reply, an Undo, or a pin that a stopped session left unfinished. Claude runs it in the background, so you don't have to tell it you sent something. It waits as long as it takes, and exits (code 3) once its server has stopped, after a `/mcp` reconnect for instance, so Claude starts the new server's ping instead. `status` shows the full command, and every tool result that ends a step says what comes next.

**When the ping can't run.** Claude Code stops background commands when the machine runs low on memory, and then waits for you. The plugin's prompt hook covers that gap: whenever you send Claude a message, `annotate pending` adds a line about any pins waiting in the window, so they come in with that message. It prints nothing when there are none, or when the project has no `.annotate` folder. To have pins picked up with nobody typing even on a busy machine, start Claude Code with `CLAUDE_CODE_DISABLE_BG_SHELL_PRESSURE_REAP=1`.

**Any page.** The overlay works inside a page's modal dialog and above the page's popovers. While a modal dialog is open, pins outside it can't be clicked, because the browser blocks the rest of the page. The overlay runs in the top frame only.

## Several agents

Several Claude Code sessions, or several agents in one session, can work through the same pins. Each session runs its own server on the project's `.annotate/` folder, and the folder keeps them apart:

- **One agent per pin.** A pin is claimed with an atomic `<id>.claim` file, so two agents never get the same one. The panel shows which agent has it.
- **Replies go back to who made the change.** Another session can read the pin but can't reply to it or resolve it. Within one session, a reply on a named agent's pin waits a minute for that agent, then any agent of the session may take it.
- **Stopped sessions hand over.** Each server touches `agents/<pid>` every 5 seconds. A pin whose session stopped can be taken over at once after a clean exit, or once that heartbeat stayed the same while the observing server beat 4 times (about 20 seconds; time the machine spends asleep doesn't count). The thread records the hand-over.
- **Changes don't collide.** Every change to a pin's file happens under an operating-system lock, which the system releases even when a server crashes.
- **Related pins.** When an agent picks up a pin, it gets the pins that may overlap: the same element or area, the same source file, or files both changes touched. `link_annotations` records conflicts, duplicates, depends on and related; links show in both panels, and a pin with a conflict gets a red ring until you decide.

One session has the browser window, since the profile is shared: `open_page` in a second session is refused for as long as the first one has it. The other sessions work from the files, and the window shows their claims, replies and resolves within 1.5 seconds.

## Source hints

A site can tell annotate where its HTML comes from, so Claude edits the right file. annotate sets the cookie `annotate=1` for each site it opens, so a site can add the hints for this window only, and only on a local environment:

- `data-annotate-*` attributes on elements, collected from the selected element up to `<html>`, nearest first. Convention: `block`, `part`, `pattern`, `post`, and `source`, which is a path relative to the project or a description such as `database: post 12 content`.
- Page-level JSON in `<script type="application/json" id="annotate-context">`, for example `{"template": "...", "template_source": "...", "theme": "..."}`.

**WordPress:** install [Annotate Source Hints](https://github.com/XVE-BV/wordpress-plugin-annotate-source-hints) as a plugin, a must-use file or with Composer. It tags blocks with their template part, pattern file or post, and notices when a Site Editor copy in the database overrides the theme file. The [WordPress boilerplate](https://github.com/XVE-BV/wordpress-fresh-boilerplate) installs it during setup.

**Laravel and other stacks:** there is no ready adapter yet. `source-hints-skill` tells Claude how to add the hints to a project.

## Privacy

The overlay's code and state are in an isolated script world, and the server talks to it only there. The page's own scripts, and session-replay tools, can't call it, read the threads and screenshots it holds, or forge pins. What you see of it sits in the page inside closed shadow roots, which the page's scripts can't look into, and the keys, text and clipboard events of a prompt or a reply are stopped before any listener of the page gets them. That keeps ordinary scripts and replay tools out. A page that sets out to watch its visitor still sees that the overlay is there and where the pointer goes, and can draw over it. Source hints are added only on local environments and only for the annotate window. Annotations and screenshots stay in the project's `.annotate/` folder.

## Tools

| Tool | What it does |
|---|---|
| `guide` | Returns the guide to working pins (the text of `feedback-loop-skill`) and unlocks the other tools |
| `open_page` | Opens a URL in the annotate window, launching it on first use, or relaunching it after you closed it |
| `wait_for_annotation` | Waits for the next annotation, reply or Undo for this session and returns it, claimed: a new pin in full, a reply or Undo on a pin the agent had before as the new messages only |
| `list_annotations`, `get_annotation` | Lists, or reads one with its image. Reading claims nothing |
| `reply_annotation` | Posts in a pin's thread; as a question, the pin turns purple until you answer |
| `resolve_annotation` | Marks one done with a note, and reports pins whose changes touched the same files. Refused while a reply waits |
| `link_annotations` | Links two pins on both sides: conflicts, duplicates, depends_on, related, or none to unlink |
| `delete_annotation`, `clear_annotations` | Deletes one, or in bulk by page and/or status |
| `screenshot` | WebP of an element, the visible page or the full page, without the overlay; very tall areas are scaled down |
| `inspect` | HTML, box, styles and source hints of any element |
| `highlight` | Points an element out to you ("this one?") |
| `set_viewport` | Mobile, tablet or desktop size, or a custom one |
| `reload_page`, `live_reload` | Reload after a change; live reload on or off |
| `status` | Storage, the browser annotate launches, the open page, counts per status, which agent holds which pin, the `annotate wait` command |

## Skills

| Skill | Comes from | What it does |
|---|---|---|
| `annotate` (`/annotate [url]`) | the plugin | The entry point: picks the page, opens it, starts the ping and waits for pins |
| `feedback-loop-skill` | the MCP server | How Claude works a pin: find the source, change, check by screenshot, resolve, undo, conflicts, other agents |
| `source-hints-skill` | the MCP server | How to make a site name the file behind each element: the contract, the local-only gate, WordPress and Laravel notes |

The two served skills are the `skills/<name>/SKILL.md` files of this repository. They are compiled into the binary and offered over MCP (`skills/list`, `skills/get` and `skill://<name>/SKILL.md` resources, SEP-2640), so they always match the tools of the binary that serves them. Claude Code 2.1.331 or later lists them as skills of the server; any MCP client can read them as resources.

To add one: a `skills/<name>/SKILL.md` whose frontmatter is exactly `name` and `description` (one line, at most 250 characters), plus a row in `src/skills.rs`. The tests fail when the two disagree.

**The guide comes first.** Every tool but `guide` refuses with a `guide-gate` message until the session has read `feedback-loop-skill`: loaded as a skill, read as its resource, or returned by the `guide` tool. That way no agent works pins without knowing the loop (the ping instead of polling, the screenshot check, replies in the thread). The server's instructions say so up front. Measured with Claude Code 2.1.341: an interactive session lists the served skills and reads `feedback-loop-skill` from the server at the moment Claude loads it, which opens the gate; `claude -p` doesn't list them, so there `guide` is the way in. A `/mcp` reconnect starts a new server, which asks once more: the gate keeps nothing on disk, and a reconnect costs one refused call.

## Storage and settings

- **Annotations:** `<project>/.annotate/`, one JSON and one WebP per annotation, plus claims, locks, heartbeats and each server's snapshot index. The folder carries its own `.gitignore`. Claude Code starts the server in the project folder; set `ANNOTATE_DIR` to keep annotations elsewhere.
- **Browser profile** with your logins: `%LOCALAPPDATA%\xve-annotate\profile` on Windows, the matching local data folder on macOS and Linux, shared by all projects. Set `ANNOTATE_PROFILE` to use another one, for example per client.
- **Browser:** the first of Chrome, Edge, Chromium and Brave that is installed, else the system's default browser. An installed one keeps its place when another browser is the default: the profile holds your logins, and a profile opened by a different browser than the one that made it can lose them. Set `ANNOTATE_BROWSER` to the executable of another Chromium-based browser to use that one.
- **A reconnect** (`/mcp`) kills the old server but leaves its window open; the next `open_page` takes that window over. When Claude Code ends a session normally, the window closes.

## Development

```bash
cargo build --release
# copy the binary into the plugin folder (gitignored):
cp target/release/annotate.exe plugin/bin/                        # Windows
cp target/release/annotate plugin/bin/annotate-darwin-arm64       # e.g. macOS on Apple silicon
claude plugin marketplace add .            # this repo is a local marketplace (annotate-dev)
claude plugin install frontend@annotate-dev
```

After rebuilding, stop the running server (it locks the binary), copy again, and reconnect it with `/mcp`.

Tooling, as in our other Rust repositories:

- `rust-toolchain.toml` pins the compiler, with rustfmt and clippy, for local builds, hooks and CI.
- [lefthook](https://lefthook.dev): run `lefthook install` once after cloning. pre-commit checks `cargo fmt`; pre-push runs clippy, the tests and `cargo deny check`.
- [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (`deny.toml`): advisories and the license allow list.
- CI (`.github/workflows/ci.yml`):
  - format, then clippy on Linux and Windows, and the tests on Linux, Windows and macOS;
  - after the tests, on all three, a smoke test with the runner's own Chrome: `tests/smoke.mjs` drives the built binary over MCP through the guide gate, the launch, a screenshot, a pin and a reply. Then it puts a user at the overlay, with keys and clicks over DevTools: a prompt that arrives as a pin, the page's own key log staying empty, a prompt the server can't read coming back, resolve and inspect. It ends with a second session being refused the window, the window closing with the server, and a named launcher on another profile being closed again. Locally: `cargo build`, then `node tests/smoke.mjs`;
  - both macOS targets type-checked on Linux;
  - cargo-deny;
  - `node --check` on `src/overlay.js`, which the binary embeds, so a syntax error would otherwise only show in the browser.

  Actions are pinned to commit SHAs. Dependabot keeps them and the crates current. Minor and patch updates of GitHub's own actions are merged by `dependabot-auto-merge.yml` once CI has passed on them; crates and other people's actions wait for a person.

  To try a browser annotate doesn't look for, on a system you don't have: run the workflow by hand (Actions, CI, Run workflow) with the browser's path on the runner, the command that installs it, and the runner. The trial job runs the smoke test with that browser as `ANNOTATE_BROWSER`.
- `.github/workflows/release.yml` checks that the Linux binaries run on an old system: they are static musl builds, and each one runs through `plugin/bin/annotate` in a Debian 11 container, where `annotate wait --timeout 0` must exit 2. This runs on every release, and on pull requests that touch `release.yml`, the launcher or `Cargo.lock`. Releases publish one at a time, and a rerun of an older tag leaves the `dist` branch as it is.

## Release

1. Set the new version in `Cargo.toml` and run `cargo build`, so `Cargo.lock` picks it up too; the release builds with `--locked`. Commit both files.
2. Tag and push, for example `git tag v0.3.1 && git push origin v0.3.1`.

The release workflow:
- runs the tests and lints on the tagged commit;
- builds the five binaries and runs the Linux ones on Debian 11;
- attaches them to a GitHub release;
- force-pushes the installable plugin, with the version stamped in `plugin.json`, to the `dist` branch;
- commits the release notes to `CHANGELOG.md` on `main`.

The XVE marketplace installs from `dist`, and users get the update when the version changes. A failed run can be rerun; when the release already exists, its binaries are replaced.

## Credits

The selection and live-feedback ideas draw on [Impeccable](https://github.com/pbakaus/impeccable)'s live mode (Apache-2.0) and on [Drawbridge](https://github.com/breschio/drawbridge). No code from either is included.

## License

MIT
