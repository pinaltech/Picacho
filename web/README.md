# Picacho in the browser

Picacho itself, built for the browser: the same app as on the desktop (the
`picacho` binary, compiled to wasm), drawn by GPUI's web platform on WebGPU
(WebGL 2 where WebGPU is missing). A site serves it with a mailbox at its own
origin; [Pinal Mail](https://mail.pinal.tech) is one such site.

```
web/
  build.sh   builds Picacho for wasm32 into OUT/picacho (default OUT: web/dist)
  shell/     the page around the canvas
    index.html, host.js   Picacho's own page and default site settings
    boot.js    loading screen: progress, start-up errors, supported browsers
    glue.js    what Picacho does in the page: settings, theme, Safari pinch
    shell.css  the loading screen's look
  crates/    what stands in for the computer a page doesn't have
    http/      reqwest's blocking client, over synchronous XMLHttpRequests
    tls/       native-tls's types (a page opens no sockets)
    proxy/     hyper-util's proxy matcher (the browser picks proxies)
    tracking/  tracking-numbers with Rust regexes in place of PCRE2 (C)
```

## What changes in the browser

Picacho keeps its whole interface. What needs a computer of its own is
swapped out (`src/web/`, `src/sys.rs`, `src/web/stubs/`):

- **Mail** comes over **JMAP** and HTTP APIs only: a page can't open the
  sockets IMAP, POP and SMTP need. The site's own mailbox
  (`picachoHost.account`) is added at start as a JMAP account on the site's
  origin, whose `/.well-known/jmap` and `/jmap/*` the site serves (Pinal
  Mail's relays them to Picacho Server with the person's token).
- **Requests** are synchronous XHRs from GPUI's Web Workers, where they are
  allowed (`crates/http`), so Picacho's protocol code runs unchanged. Hosts
  other than the page's go through the site's relay (`picachoHost.relay`,
  `GET|POST <relay>?url=<address>`): images in mail, DNS over HTTPS for
  server discovery (`stubs/auth.rs`).
- **Threads** are Web Workers sharing the module's memory (`wasm_thread`,
  patched without `eval`; see Picacho-Patches), so the page must be
  cross-origin isolated.
- **Files** live in memory for the visit (`src/web/fs.rs`), and so does the
  mail database (SQLCipher built for wasm32): the mail itself is on the
  server and comes back on the next visit.
- **The keychain** is the browser's storage for the site (`src/web/secrets.rs`).
- **Notifications** are the browser's, once the page may show them.
- **Not in the browser:** IMAP, POP and SMTP accounts, Proton (its library
  needs sockets and Tokio), S/MIME (OpenSSL), security keys and smart cards,
  DKIM/SPF/DMARC verdicts and brand logos (no resolver), the system
  spellchecker, printing, the tray and the background process.

## Build

```sh
rustup toolchain install nightly --component rust-src --target wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked   # must match ../Cargo.lock
brew install llvm                                           # clang for wasm32 (SQLCipher)
web/build.sh            # or: web/build.sh path/to/site/public
PICACHO_WEB_PROFILE=web-dev web/build.sh   # faster, larger, for trying things
```

The page must be served with `Cross-Origin-Opener-Policy: same-origin` and
`Cross-Origin-Embedder-Policy: require-corp`, and its content security
policy needs `'wasm-unsafe-eval'` and `blob:` workers.

## Embedding Picacho in a site

`build.sh OUT` writes `OUT/picacho/` and, only when `OUT/index.html` doesn't
exist yet, Picacho's own page and `host.js`. A site keeps its own page: it
loads `host.js`, then `picacho/glue.js`, then `picacho/boot.js` as a module,
with the loading screen's markup from `shell/index.html`.

`host.js` sets `window.picachoHost`:

| Field | Default | |
| --- | --- | --- |
| `name` | `Picacho` | product name in the loading screen's messages |
| `brand` | `{ name: 'Picacho', icon: 'brand/picacho.svg' }` | topbar logo (a Picacho asset) and name |
| `relay` | `null` | path that fetches other sites (see above) |
| `account` | `null` | `{ email, name }`: the site's mailbox, over JMAP at the site's origin |
| `help` | `{}` | `{ browser, start }`: help links for start-up failures |
| `signOut` | `null` | where to go to sign out |

The site can draw its own controls over the topbar's trailing end and keep
room for them with `picachoSetTopbarInset(px)`; `picacho-theme` events (and
`data-theme` on `<html>`) follow Picacho's appearance.
