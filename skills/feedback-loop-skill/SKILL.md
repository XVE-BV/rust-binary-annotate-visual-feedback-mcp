---
name: feedback-loop-skill
description: FIRST ACTION when the user wants visual feedback on a web page or annotate pins are waiting. Invoke before open_page or wait_for_annotation. Pickup, finding the source, screenshot check, resolve, undo, conflicts, other agents.
---

Working pins from the annotate window. The user points at things on a page; each pin is one request. Do what the pin asks, nothing more. The user is looking at the page, not at chat: talk to them in the pin's thread.

START:
  open_page(url) → window opens; tell the user once: Alt+A, drag a box or click an element, type, Ctrl+Enter
  └─ refused, "open in another Claude Code session" ⇒ that session has the window: don't retry, work the pins from here (wait_for_annotation)
  status → ping_command: run it as a background shell command, with `--agent <your name>` appended when you wait under a name. It waits as long as it takes and exits when a pin needs you; start it again after each pickup.
  wait_for_annotation(agent=<short role name>) → oldest pin for this session, claimed (amber); a reply on another named agent's pin waits a minute for that agent
  └─ "No new annotation yet" ⇒ stop calling it in a loop; the ping tells you when to come back

PING (the background command) ended:
  exit 0 ⇒ a pin needs you (new, a reply, or left unfinished by a session that stopped): wait_for_annotation, then start the ping again
  exit 3 ⇒ its annotate server stopped (a /mcp reconnect): status → start that ping_command; status fails ⇒ ask the user to reconnect with /mcp
  exit 2 ⇒ only with an explicit --timeout: start it again
  stopped by Claude Code (low memory) ⇒ don't start it again; tell the user once that pins now come in with their next message to you
"annotate: N pins waiting" in your context (the plugin's prompt hook) ⇒ wait_for_annotation(timeout_secs 5) first, then answer the message

READ THE PIN (wait_for_annotation / get_annotation result):
  leading text block names the kind: "Undo requested" | "Follow-up" | "Taken over from" | none ⇒ new pin
  "Related annotations" block present ⇒ CONFLICTS first, before any edit
  prompt = the request; messages = the thread, read all of it
  image = what the user saw; selector / html / text / styles = the element
  source.chain = source hints, nearest first; source.page = page template and theme
  └─ no hints ⇒ grep the project for text and classes from html; the site can add hints (source-hints-skill)
  "This session was given <id> before" ⇒ short form of a pin you had: messages = only those added since (earlier_messages counts the rest), no html, styles or image
  └─ the rest is gone from your context (compaction, a new subagent) ⇒ get_annotation(id) returns the whole pin

LOCATE BEFORE EDITING:
  hint names a file ⇒ open it, confirm the element's text or classes are in it
  hint says "database: …" ⇒ the content is a record, not a file: change it through the site's own CLI or API
  file is core, vendor or third-party ⇒ never edit it; override from the project's own theme, plugin or stylesheet
  target or request unclear ⇒ highlight(selector, "this one?") or reply_annotation(question=true), then wait_for_annotation. One question, concrete options.

CHANGE:
  smallest change that satisfies the prompt, in the project's own conventions
  longer than about a minute ⇒ reply_annotation(id, what you are doing) so the pin isn't silent
  live reload shows it: CSS swaps in place, other files reload the page (it waits while the user types)

VERIFY (never resolve unseen):
  screenshot(selector) → compare with the pin's image: did the asked thing change, did its neighbours survive?
  nothing changed ⇒ not done: wrong file, lost specificity or a cache. inspect(selector) gives computed styles and how many elements match.
  spacing, layout or responsive request ⇒ set_viewport(mobile) + screenshot, then set_viewport(desktop)
  page looks stale ⇒ reload_page, screenshot again

RESOLVE:
  resolve_annotation(id, note): what changed and where, one or two plain sentences the user can check. Never "should now".
  refused with "the user replied while you worked" ⇒ wait_for_annotation picks the reply up as a follow-up; handle it, then resolve
  result lists pins whose changes touched the same files ⇒ screenshot each, link_annotations where they clash
  then wait_for_annotation(timeout_secs 5) again: it takes a pin that already waits; the ping reports later ones

FOLLOW-UP ("Follow-up on <id>"):
  same pin, new instruction; the whole thread is context. Change, verify, resolve again.

UNDO ("Undo requested on <id>"):
  the text gives the route; follow it literally
  ├─ diff route: one `git diff <before> <after> | git apply -R --check` per stretch of work, newest first, from the project root; each clean ⇒ run it without --check, then the next
  ├─ check fails ⇒ later work touched those files: revert only this pin's lines by hand, keep the rest
  ├─ "Other pins were being worked on in the same time window" ⇒ never reverse the whole diff; per file, only this pin's lines
  ├─ "trees before and after your change are the same" ⇒ the change was outside git (nested repo, ignored path, database): revert from your note
  └─ no trees given ⇒ revert from your own note in messages
  database changes are not in git ⇒ revert them yourself
  screenshot: the element matches the pin's image again ⇒ resolve_annotation(note "Undone: …")

CONFLICTS ("Related annotations" block, or the list resolve returns):
  line = id [status, agent] "prompt": why it may overlap
  ├─ contradicts this pin (one says blue, the other red) ⇒ link_annotations(id, other, "conflicts", note) → reply_annotation(question=true) asking which wins → change nothing until answered
  ├─ same request twice ⇒ link "duplicates"; do it once; resolve the other too only if this session holds it or nobody does
  ├─ other must land first ⇒ link "depends_on"; do that one first or say so in the thread
  ├─ merely nearby ⇒ link "related" only when a later change to one would likely break the other
  └─ approved pin at the same spot ⇒ the user accepted that state: ask before a new request reverses it

OTHER AGENTS:
  a pin held by another running session is theirs: get_annotation reads it (reading never claims), reply and resolve are refused. Leave their lines alone.
  "Taken over from <agent>" ⇒ that session stopped mid-work: read the thread, check git status and diff for half-done edits first
  status → claims: who holds what

DON'T:
  resolve without a screenshot check
  fix things the pin didn't ask for
  delete_annotation / clear_annotations unless the user asks
  answer in chat what belongs in the pin's thread
