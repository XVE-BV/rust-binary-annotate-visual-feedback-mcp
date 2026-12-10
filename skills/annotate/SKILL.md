---
name: annotate
description: Start a visual feedback session. Opens a page in the annotate window and works the pins the user leaves there. Use when the user types /annotate, with or without a URL, or asks to annotate a page.
argument-hint: "[url]"
---

Start an annotate session. URL from the user: $ARGUMENTS

1. Load `feedback-loop-skill` and follow it for everything after this file. The annotate tools refuse ("guide-gate") until this session has read it.
   ├─ listed as a skill of this plugin's MCP server (name ends in `:feedback-loop-skill`) ⇒ invoke it
   ├─ not listed (older Claude Code, or a `claude -p` run) ⇒ call the annotate tool `guide`: it returns the same text
   └─ a tool still answers "guide-gate" (also after a /mcp reconnect) ⇒ call `guide` once, then retry
2. Pick the page:
   ├─ URL given ⇒ that one
   ├─ none ⇒ `status`: a window already open on a page ⇒ keep it
   ├─ else the project's local site URL from CLAUDE.md or README
   └─ still none ⇒ ask for it, one line
3. `open_page(url)`. Tell the user in one short message: press Alt+A, drag a box or click an element, type what should change, Ctrl+Enter.
4. `status` → run `ping_command` as a background shell command, then `wait_for_annotation`.
5. `list_annotations(status "all")` shows pins from earlier sessions: mention open or done ones in one line, don't act on done or approved ones.

No annotate tools in this session ⇒ the plugin's MCP server isn't connected: tell the user to run /mcp and reconnect it. Don't fall back to another browser tool.
