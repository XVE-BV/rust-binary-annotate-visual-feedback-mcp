---
name: source-hints-skill
description: Use when annotations arrive without a source file, or the user wants annotate to point at the right template of a site (WordPress, Laravel, any server-rendered app). Adds data-annotate source hints, local only, annotate window only.
---

Making a site tell annotate where each element comes from. Without hints a pin carries selector, HTML, styles and a screenshot. With hints it also names the file or database record to edit.

CONTRACT (all the overlay reads):
  data-annotate-<key>="value" on the element or any ancestor → one object per hinted element in source.chain, nearest first
  ├─ data-annotate-source = the one that matters: path of the file to edit, or "database: <what> <id> (<how to edit it>)" when no file holds it
  └─ every other key is free context for the agent: block, part, pattern, component, view, post, model
  <script type="application/json" id="annotate-context">{…}</script> anywhere in the page → source.page
  └─ template_source = file of the page-level template: the fallback when no element hint has a source
  nearest source = the pin's "where": shown in the panel, used to spot pins that touch the same file

GATE (both conditions, every time):
  environment is local ⇒ hints carry file paths, never emit them in production
  request has cookie annotate=1 ⇒ open_page sets it for the opened site; normal browsing gets untouched HTML
  page or edge cache in front of the app ⇒ off locally, or vary on the cookie, else hints leak or never show

RULES FOR A HINT:
  path relative to the project root (where Claude Code runs), forward slashes: the agent opens it as written
  name what a developer would edit: the child theme's file over the parent's, the published override over the vendor original
  one hint per rendered unit, on its outermost element; don't tag every node
  content from the database ⇒ say so in source, so the agent doesn't hunt for a file
  no secrets, absolute paths or user data in hints
  the gate is checked at request time, never baked into a compiled or cached template

WORDPRESS (block themes): install Annotate Source Hints, don't write it
  plugin: github.com/XVE-BV/wordpress-plugin-annotate-source-hints (one file, gate built in)
  ├─ no Composer ⇒ `wp plugin install https://github.com/XVE-BV/wordpress-plugin-annotate-source-hints/releases/latest/download/annotate-source-hints.zip --activate`, or the single file into wp-content/mu-plugins/
  ├─ Composer ⇒ add the repo as a vcs repository, `composer require --dev xve-bv/annotate-source-hints`
  ├─ needs WP_ENVIRONMENT_TYPE=local; paths are relative to the nearest folder above WordPress with .git, else set ANNOTATE_SOURCE_HINTS_ROOT
  └─ what it does, for a classic theme or a custom variant:
  first lines: return unless wp_get_environment_type() is 'local' and $_COOKIE['annotate'] is set
  render_block filter + WP_HTML_Tag_Processor on the block's first tag:
  ├─ data-annotate-block = block name, unless already set (inner blocks render first, the innermost name wins)
  ├─ core/template-part ⇒ data-annotate-part + source: parts/<slug>.html in the theme, or "database: wp_template_part post <id>" when get_block_template() reports source 'custom' (a Site Editor copy overrides the file)
  ├─ core/pattern ⇒ data-annotate-pattern + source: the registered pattern's filePath, fallback get_theme_file_path('patterns/<name>.php')
  ├─ core/post-content ⇒ source "database: post <id> content (edit the post, not a theme file)"
  └─ $instance->context['postId'] set ⇒ data-annotate-post
  wp_footer, late priority: print annotate-context with theme, template id, template_source and the post id on singular pages; wp_json_encode with JSON_HEX_TAG
  classic theme ⇒ template_source from the global $template

LARAVEL (Blade): no ready adapter, build it in the project; check each API against the installed version
  gate: app()->environment('local') and the annotate cookie. The browser sets it unencrypted ⇒ exclude 'annotate' from cookie encryption (bootstrap/app.php, encryptCookies(except: [...])) or read $_COOKIE.
  element hints: a Blade directive that prints data-annotate-source on a view's root element
  ├─ take the path from the compiler at compile time (the path being compiled), relative to base_path(); __FILE__ inside a view is the compiled cache file, useless
  ├─ emit PHP that checks the gate when the view runs; compiled views are cached, a compile-time gate sticks
  └─ php artisan view:clear after changing the directive
  page context: a view composer on '*' remembers the first view of the request (the page view); the layout prints annotate-context with its path and the route name before </body>
  Livewire ⇒ root element names both files: the class and its Blade view
  vendor views (packages, Filament) ⇒ hint the published copy or the project class that configures the screen, never a path under vendor/

ANY OTHER STACK (Twig, Rails, Django, static generators):
  the same two pieces behind the same gate: an attribute on each template's root element, one JSON script for the page template

VERIFY:
  open_page(url) → inspect(selector of a hinted element) ⇒ source.chain lists the hints nearest first, source.page the context
  same URL in a normal browser, no cookie ⇒ view-source shows no data-annotate attribute
  nothing shows ⇒ the cookie isn't reaching the app (encryption, a cache, another host) or the environment check is false
