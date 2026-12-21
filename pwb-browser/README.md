# pwb-browser — layer 2: runtime & tiny_skia renderer

`pwb-browser` opens a `.pwb` binary bundle, decompiles it back into a Plain DOM AST, applies Plain Stylesheets (`.pss`) rules, executes PlainJS (`.pjs`) script payloads in the QuickJS-NG engine with `document` bindings, and renders the page directly in a native desktop window.

## Renderer & typography features

- **tiny_skia 2D surface**: Software-rasterized 2D canvas drawing powered by `tiny-skia` (not GPU-accelerated Skia).
- **Crisp TTF text rasterization**: Powered by `ab_glyph` to outline and render system TTF fonts (Arial/Helvetica/DejaVu) with Porter-Duff alpha blending.
- **Theme system (`.ptheme`)**: UI colors, site default colors, chrome layout, icon set, and pixel sizes in `~/.pwb/themes`, hot-reloaded while the browser runs. See [docs/themes.md](docs/themes.md).
- **Gently scaled pixel sizing**: Buttons, text, and spacing use theme pixel sizes scaled by window size instead of viewport-height fractions, so controls are neither tiny nor oversized.
- **HiDPI / OS scaling**: Layout runs in CSS pixels and rasterizes into the window's physical pixel buffer, so on Retina, Wayland fractional scaling, or a Windows monitor with 125–200% scaling the page is the right size *and* drawn at full device resolution (vector text, borders, and images are not upscaled). The compositor's scale factor is followed live when the window changes monitors; `PWB_SCALE=<factor>` forces one when a compositor reports something unexpected.
- **PlainJS runtime (`.pjs`)**: QuickJS-NG embedded engine executing `.pjs` scripts with custom `document` DOM manipulation APIs.
- **Content-bound scrolling**: Scroll position capped to content height with a visual scrollbar.
- **Text selection & clipboard**: Page and input text selection, `Ctrl/Cmd+A` select all, `Shift+arrows`/`Home`/`End` input selection, `Ctrl/Cmd+C/X/V` copy/cut/paste (Copy needs a selection, Paste replaces it), all through one long-lived `arboard` handle (so X11/Wayland clipboard managers keep the contents).
- **Context menu**: Right-click shows native menus on macOS (AppKit) and Windows 10/11 (Win32), and an in-window menu on Linux (X11/Wayland expose no popup-menu API to winit apps without a desktop toolkit). The items are context-sensitive: Cut/Copy only with a selection, Paste inside inputs and the URL bar, Select All, Inspect Element (disabled when devtools are unavailable), and Open Link in New Tab / Copy Link Address on links. The painted Linux menu also supports ArrowUp/ArrowDown plus Enter. Click outside or press Escape to dismiss.
- **PNG images**: `<image>`/`<img>` decodes PNGs (file paths, `file://`, or `data:image/png;base64,…`), caches them, and scales them to the layout box; unreadable sources show a placeholder.
- **Native links**: Clicking `<link href="…">`/`<a href="…">` (or text inside it) follows the target through the normal navigation path, with no JavaScript required.
- **Downloads**: `Ctrl/Cmd+S` saves the current page as a `.pwb` bundle plus a `<name>_files/` folder with its images (inline `data:` images and on-disk assets). Links and addresses pointing at a file PlainWeb cannot render — images, PDFs, or any unknown extension — download to disk instead of failing, with the type detected from the extension or the file's leading bytes. Files go to `PWB_DOWNLOADS`, else `~/Downloads`, else `~/.pwb/downloads`, and never overwrite an existing file.
- **Verified authorship & page isolation**: signed artifacts are verified on decode (a tampered or missing author signature is rejected with a readable error page), and every top-level navigation gets a fresh QuickJS context and DOM/async state so one page cannot leave globals or handlers behind. Unsigned bundles remain supported.

## Native system domains

| System domain | Protocol service role |
|---------------|----------------------|
| **`search.plain`** | Decentralized search engine API & dynamic interface handler (`plain://search?q=query`). Nodes participate in indexing and ranking. |
| **`devtools.plain`** | Built-in Developer Tools DOM & Style Inspector (`F12` or `Cmd/Ctrl + Shift/Opt + I/J`). |
| **`register.plain`** | Domain claim console (`plain://register.plain`). Claim a `.pwb` name for a content ID: the claim is signed by your identity, gossiped to peers, persisted locally, and resolvable across the swarm. |
| **`gossip.plain`** | P2P gossip announcements for artifact propagation across peers. |
| **`nodes.plain`** | Decentralized peer routing table and health discovery. |
| **`network.plain`** | Live node status: listen/discovery/STUN addresses, peer table, and local index/store/registry counts. |
| **`help.plain`** | Help index linking every system domain, plus namespace, hosting, and credit rules. |
| **`shortcuts.plain`** | Keyboard and mouse shortcut reference, linked from `help.plain`. |
| **`chat.plain`** | Private end-to-end encrypted chats and public chat rooms (`chat.plain?room=<name>`). |
| **`blog.plain`** | The single global feed of signed blog entries, received live. |

## Official (`.plain`) vs unofficial (TLD list) sites

`.plain` is the **official** namespace. It is strictly reserved for the browser's built-in pages: the system protocols (`search.plain`, `devtools.plain`, `register.plain`, `gossip.plain`, `nodes.plain`, `network.plain`, `help.plain`, `shortcuts.plain`, `chat.plain`, `blog.plain`) and the shipped content pages (`welcome.plain`, `demo.plain`). No user, miner, or node can claim or register a `.plain` domain — registration attempts are rejected by `pwb-node::domain`.

The **unofficial** namespace is the claimable TLD list `.pwb`, `.non`, `.yep`, `.lam`, `.arch`, `.vio`, `.meh`, `.son`, `.isuearchbtw`, `.org`, `.net`, `.com`: any site created and claimed by network participants (e.g. `mysite.pwb`, `club.non`). Names outside the list are refused. See [docs/tlds.md](../docs/tlds.md).

## PlainJS (`.pjs`) `document` API

PlainWeb embeds the QuickJS-NG JavaScript engine (`rquickjs`). PlainJS scripts access a lean `document` object:

- `document.selector("query")` — query DOM element by `.class`, `#id`, or tag name.
- `document.getElementById("id")` — shorthand for `selector("#" + id)`.
- `element.text` — the element's text content.
- `element.getText()` / `element.setText(t)` — get or set element text.
- `element.html` — the element's markup.
- `element.getHtml()` / `element.setHtml(h)` — get or set element markup.
- `element.setStyle(prop, val)` — set a CSS/PSS property dynamically.
- `element.onClick("js_code")` — register a click handler.
- `element.addEventHandler("event", "js_code")` — register an event handler for any event.
- `console.log(...)` — debug output.

Event handlers run with `this` bound to the element, so `this.setText("Clicked!")` works inside a handler:

```js
var btn = document.getElementById("main-btn");
btn.onClick("this.setText('Clicked!');");

var btn2 = document.getElementById("ctx-btn");
btn2.addEventHandler("contextmenu", function(evt) {
    evt.preventDefault();
    this.setText("menu suppressed");
});
```

## Script globals

The page script (and devtools) get these globals, backed by Rust:

- `fetch(url, {method, headers, body})` — async HTTP on a background thread; returns a Promise with `ok`, `status`, `statusText`, `headers`, `text()`, `json()`, `arrayBuffer()`. Only absolute `http:`/`https:` URLs. CORS is enforced by default: a page has no web origin, so every response must send `Access-Control-Allow-Origin: *`. Build with `--features permissive-cors` to opt out for local development (this does not lift the address rules below). See "What pages may connect to".
- `setTimeout` / `setInterval` / `clearTimeout` / `clearInterval` — driven by the winit event loop.
- `localStorage` / `sessionStorage` — `getItem`/`setItem`/`removeItem`/`clear`/`key`/`length`. `localStorage` persists per bundle to `~/.pwb/<bundle-hash>.json` (override with `PWB_STORAGE_DIR`).
- `alert` / `confirm` / `prompt` — native dialogs on macOS (NSAlert), Linux (zenity/kdialog/yad via `tinyfiledialogs`), and Windows (task dialogs), with console fallbacks when no GUI backend is available (`PWB_HEADLESS` forces the fallback). Right-click menus are native on macOS and Windows, and painted in-window on Linux.
- `crypto.getRandomValues()` / `crypto.randomUUID()` and `btoa` / `atob` (Latin-1 binary strings).
- `performance.now()` — monotonic milliseconds.
- Page scripts cannot read, change, focus or cover the browser's chrome (tab strip, address bar, error banner), and cannot reach the devtools panel. Attributes that would hide or move the window's root box are ignored. The devtools console shares the page's JavaScript globals, so a page that overrides built-ins can act on the devtools panel (not the chrome) while you use it.
- DOM building: `document.createElement(tag)`, `el.appendChild` / `removeChild` / `remove`, `el.setAttribute` / `getAttribute` / `removeAttribute`, plus `document.body`.
- `WebSocket(url)` — full-duplex over a background thread; `onopen` / `onmessage` / `onclose` / `onerror`, `send()`, `close()`, `readyState`. Only `ws:`/`wss:` URLs without credentials; redirects are not followed.

### What pages may connect to

`fetch` and `WebSocket` follow these rules. They are enforced in Rust, so calling the internal bindings does not avoid them.

- Public addresses only. Loopback, private (`10/8`, `172.16/12`, `192.168/16`), carrier-grade NAT (`100.64/10`), link-local, unspecified, multicast and reserved IPv4 ranges are blocked. On IPv6 only global unicast (`2000::/3`) is allowed, without 6to4, Teredo and documentation ranges, so `::1`, unique-local, link-local, IPv4-mapped and NAT64 addresses are blocked too.
- The check runs on the addresses a name resolves to, the connection goes to exactly those addresses, and each redirect hop of a `fetch` is checked again. There is no setting that turns it off, so pages cannot talk to servers on your machine or LAN; to develop against a local API, there is currently no option.
- Every request carries `Origin: null`.
- A request a plain form could not make (a method other than `GET`/`HEAD`/`POST`, or a header outside the safelisted `Accept`, `Accept-Language`, `Content-Language` and form or plain-text `Content-Type`) is first asked about with an `OPTIONS` preflight, again at each redirect target. The answer needs a success status, `Access-Control-Allow-Origin: *`, and the method and headers in `Access-Control-Allow-Methods`/`-Headers` (`*` counts, except for `Authorization`). At most 5 redirects are followed.
- This machine's own addresses are blocked even when public, as are IPv6 addresses in the same /64 as the address it would reach them from.
- `fetch` methods: `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`. `Host`, `Origin`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Keep-Alive`, `Cookie`, `Upgrade`, `TE`, `Trailer`, `Expect`, `Proxy-*` and `Sec-*` headers set by a page are dropped. A malformed header name or value rejects the request.
- Scripts get the same `NetworkError: request failed` for a blocked address, an unknown name and a failed connection; the reason is printed to the browser's stderr.

Limits: a LAN device or router with a public IPv4 address or a global IPv6 address outside your own /64 is not detected, and neither is your router's public IP when it is not this machine's own. On IPv6-only networks that use NAT64, IPv4-only sites cannot be reached from pages. System HTTP proxy settings are not used.

## Usage

```sh
# Open a local .pwb file
cargo run -p pwb-browser -- --file path/to/bundle.pwb
cargo run -p pwb-browser -- -f path/to/bundle.pwb

# Open via file.pwb pseudo-domain
cargo run -p pwb-browser -- file.pwb/path/to/bundle.pwb

# Open the official built-in welcome page
cargo run -p pwb-browser -- welcome.plain

# Join a swarm through a bootstrap peer (or set PWB_BOOTSTRAP)
cargo run -p pwb-browser -- --bootstrap '<host:port>/<hex_pubkey>' mysite.pwb

# Fetch a published join descriptor instead of a hand-copied bootstrap link
# (the default descriptor is used when no --bootstrap/--connect is given;
# --no-join disables it)
cargo run -p pwb-browser -- --join https://example.org/join.json mysite.pwb

# Pin funding attestors instead of trusting the live peer neighborhood
cargo run -p pwb-browser -- --trust-anchor <hex_pubkey> mysite.pwb

# Search, content fetch, and .pwb resolution use onion circuits by default;
# --direct switches to the direct transport and reveals your address.
cargo run -p pwb-browser -- --direct mysite.pwb

# Emit decoy onion cells at randomized intervals (opt-in; costs bandwidth)
cargo run -p pwb-browser -- --cover-traffic welcome.plain

# Private mode: no UDP socket and no direct connection; pages, search and
# fetches go through a gateway over a SOCKS5 proxy (normally Tor). No claims,
# hosting, page networking or onion chat; see docs/private-mode.md.
cargo run -p pwb-browser -- --private --gateway '<host>:7930/<gateway_hex>' "search.plain?q=term"

# Open an unofficial registered network domain
cargo run -p pwb-browser -- mysite.pwb

# Open a system domain
cargo run -p pwb-browser -- search.plain?q=plainweb

# Show help
cargo run -p pwb-browser -- --help
```

## Themes

Browser chrome and page defaults are themeable. Themes are JSON-like `.ptheme` files in `~/.pwb/themes`, which the browser creates and fills with `default-dark`/`default-light` whenever they are missing or the folder is empty; they can be switched from the toolbar's settings page and reload automatically when edited. Pages the browser ships itself (`*.plain` system pages and the builtin `webpages/`) take the theme's page colors too, so they match the chrome instead of always rendering dark. See [docs/themes.md](docs/themes.md) for the format and every key.

## Documentation

Detailed design decisions and architecture documentation live in the [`docs/`](../docs/) folder. Browse everything from the [docs index](../docs/README.md):

- [Protocol Reference](../docs/protocol.md) — pinned wire/onion/discovery constants and the `.plain` security rule.
- [§1 Core Architecture](../docs/design/01-core-architecture.md) — the shared `pwb-core::net::NodeEngine` both this browser and `pwb-node` instantiate.
- [§2 Onion Routing & Encryption](../docs/design/02-onion-routing.md) — fixed-size cells, path rules, and cover traffic.
- [§3 Decentralized Node Discovery](../docs/design/03-node-discovery.md) — beacons, `plain://nodes.plain?connect=...` links, and QR pairing.

## Platform-specific code

Native popup menus exist only on macOS and Windows; Linux paints its menu in
the window. Anything used solely by the native path — the menu callback,
its result slot, and the helper that drains it — must be gated with
`#[cfg(any(target_os = "macos", target_os = "windows"))]`, including struct
fields and initializers. Shared menu data and actions (`entries`, `perform`,
and `Action`) stay cross-platform. CI builds with `RUSTFLAGS=-D warnings`, so
an ungated private native-only item becomes a Linux `dead_code` error even
though macOS and Windows builds pass.

## Browser shell (2026-10-22)

Every page is rendered under a fixed browser chrome:

- **Tabs** — click a tab to switch, `+` opens a new one. `Ctrl/Cmd+T` opens a
  tab, `Ctrl/Cmd+W` closes the active tab (the last tab becomes
  `welcome.plain`), `Ctrl/Cmd+Shift+T` reopens the last closed tab,
  `Ctrl+Tab` / `Ctrl+Shift+Tab` (and `Ctrl/Cmd+PageDown`/`PageUp`) cycle tabs,
  and `Ctrl/Cmd+1…8` / `Ctrl/Cmd+9` jump to a tab / the last tab.
- **Address bar** — `Ctrl/Cmd+L` (or `Alt+D`, `F6`) focuses and selects the
  URL, Enter navigates, and a bare word becomes `search.plain?q=…`. The
  current URL is always visible.
- **History** — `Alt+Left` / `Alt+Right`, `Ctrl/Cmd+[` / `Ctrl/Cmd+]`, and the
  `Back` / `Fwd` buttons walk each tab's history. `history.plain` lists the
  session.
- **Reload** — `Ctrl/Cmd+R`, `F5`, or the `Reload` button.
- **Save page** — `Ctrl/Cmd+S` writes the page bundle and its images to the
  downloads directory (see above).
- **Bookmarks** — `Ctrl/Cmd+D` or the `Save` button toggles the current page;
  `bookmarks.plain` lists saved pages as native links.
- **DevTools** — `F12`, `Ctrl/Cmd+Shift+I/J`, or `Cmd+Option+I/J` on macOS;
  `Ctrl/Cmd+Shift+C` (and `Cmd+Option+C`) opens the inspector in pick mode.
- **Connection badge** — `● N peers` (green) or `● offline` (red) mirrors the
  live peer table; clicking it opens `network.plain`.

Tabs, per-tab history, and bookmarks persist across restarts in
`$PWB_DATA/session.json` (default `$HOME/.pwb/session.json`). Writes use a
temp file + rename so a crash cannot truncate the session.

Artifacts, the search index, `.pwb` claims, and the credit ledger live under
`$PWB_DATA` (default `$HOME/.pwb/browser`); per-bundle `localStorage` follows
`PWB_STORAGE_DIR` (default `$HOME/.pwb`). The data directory is deliberately
separate from `pwb-node`'s `$HOME/.pwb/data`: the browser embeds a full node,
and two live processes must not append to one ledger or flush one index. Set
`PWB_DATA` to the same directory only when you mean to share a profile. The chrome is a
fixed 92px DOM bar; layout reserves its height above the page (and keeps it
pinned while scrolling), so it works on every page without JavaScript
privileges and never covers the first lines of content.
