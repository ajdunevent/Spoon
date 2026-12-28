# Developing Spoon

Spoon is built in two parts, like
[Piopio](https://dev.dunevent.net/aj/Piopio):

- **`spoon-daemon`** does all the Matrix work on top of
  [matrix-rust-sdk](https://github.com/matrix-org/matrix-rust-sdk): syncing,
  storage, encryption. It never loads GTK.
- **`spoon`** is the GTK 4 and libadwaita window, after Piopio's. It only shows
  what the daemon knows and sends it the user's actions over D-Bus. Closing it
  ends the process and frees its memory.

## Layout

| Path | What it is |
| --- | --- |
| `crates/spoon` | The window (`net.dunevent.Spoon`) |
| `crates/spoon-daemon` | The background service (`net.dunevent.Spoon.Daemon`) |
| `crates/spoon-dbus` | Bus names, object paths and client proxies: the D-Bus API |
| `tests/server` | Throwaway local servers for the end-to-end tests |
| `data` | Desktop file, metainfo, D-Bus service files, icons, styles |
| `po` | Translations |
| `build-aux` | Flatpak manifest for the GNOME 51 runtime, and scripts |

## Building

The supported build is the Flatpak on the GNOME 51 runtime:

```sh
build-aux/dev.sh
```

It asks for the architecture, whether to write a Flatpak to `dist/`, install it,
or both, and how much to optimise. Compiled code is kept in `.flatpak/`, so only
what changed is built again.

A clean build, as it would be published:

```sh
flatpak-builder --user --install --install-deps-from=flathub --force-clean \
    build-dir build-aux/net.dunevent.Spoon.Devel.yml
flatpak run net.dunevent.Spoon
```

For quick work outside Flatpak, with Rust 1.96:

```sh
cargo run -p spoon-daemon &
cargo run -p spoon --no-default-features   # GTK 4.14+, libadwaita 1.5+, GtkSourceView 5, libspelling
```

`SPOON_LOG=debug` gives more output from the daemon, `SPOON_DATA_DIR` moves its
data.

## Testing

The tests run real daemons against a throwaway homeserver, and need
`dbus-daemon` and Synapse (`pip install matrix-synapse`):

```sh
tests/server/run.sh cargo test

# Signing in with the browser, through the Matrix Authentication Service:
MAS=/path/to/unpacked/mas tests/server/run-mas.sh cargo test --test browser_login
```

`tests/server/demo.py` fills the test server with chats to look at.

## Translating

Every text Spoon shows goes through gettext. `build-aux/update-pot.sh` gathers
them into `po/spoon.pot`; a translation is `po/<language>.po`, listed in
`po/LINGUAS`, and is built into the app with it. Places like `{name}` are filled
in by the app and stay as they are, though they can move within the sentence.

## Borrowing from other clients

- [Fractal](https://gitlab.gnome.org/World/fractal) is GPL-3.0-or-later like
  Spoon: its code can be reused, keeping its copyright notices.
- Element's apps are AGPL-3.0 (or commercial): look at how they behave, don't
  copy their code. matrix-rust-sdk, which holds most of what Element X does, is
  Apache-2.0.

Code from here must not be submitted to Fractal, which doesn't accept
contributions made with LLMs.

## Licensing

Spoon is GPL-3.0-or-later; see [LICENSE](../LICENSE).
