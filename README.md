# TaggerTuned

A music tagger for Linux, rewritten in Rust and packaged as a sandboxed Flatpak.
It's a general-purpose tagger for tidying large music libraries and filling in their
metadata, whichever player or server you use. [Navidrome](https://www.navidrome.org/)
gets first-party support: an optional checker for its
[tagging guidelines](https://www.navidrome.org/docs/usage/library/tagging/).

TaggerTuned is a fork and full rewrite of [Nickvision Tagger](https://github.com/NickvisionApps/Tagger).
The rewrite aims for:

- **Security:** memory-safe Rust, a minimal Flatpak sandbox, a strict dependency
  policy, and treating every file and network response as untrusted input.
- **Maintainability:** a small, well-tested codebase with few dependencies.
- **Standard, interoperable tags:** the field names MusicBrainz Picard writes, so
  files work across players and servers.
- **First-party Navidrome support:** tags written so that albums group correctly,
  artists link properly and dates sort correctly in Navidrome.

> **Status: early development.** The core library can read and write tags in every
> supported format. Library scanning, the Navidrome checks and the user interfaces are still to come, so the app isn't usable for tagging
> yet. The original .NET application lives in [`legacy/`](legacy/) for
> reference while porting.

## Planned features

- Read and edit tags for many files at once, across subfolders (MP3, FLAC, Ogg Vorbis,
  Opus, M4A/AAC, WAV, AIFF, APE, WavPack). WMA isn't supported in the first release.
- An optional **Navidrome conformance checker** that finds the tagging problems that split albums
  or mis-credit artists (inconsistent album artists, missing compilation flags, mixed-up
  release and recording dates, multi-artist strings without proper multi-value tags) and
  suggests fixes.
- **MusicBrainz lookups** to match albums to releases and fill in complete metadata,
  including MusicBrainz IDs, plus cover art from the Cover Art Archive.
- An optional **AI assistant** that works with any OpenAI-compatible API, including
  local models such as Ollama, to help clean up a library programmatically. The assistant
  can only *propose* changes. Nothing is written until you review and apply it.
- **Preview, apply and undo** for every change, whether it's a manual edit, a
  MusicBrainz match or an AI suggestion.
- Album art, lyrics (synced and unsynced), filename ↔ tag conversion, and playlists,
  carried over from the original app.
- A command-line interface (`taggertuned-cli`) for batch and scripted use.

## Security and privacy

These are the design commitments the first release is built around. The `unsafe` ban
and the supply-chain checks are already enforced. The others arrive with the features
they apply to.

- **No broad filesystem access.** You choose your music folder through the desktop's
  file chooser portal. The app doesn't request access to your home directory. Very large
  libraries can opt in to direct `~/Music` access with `flatpak override` if needed.
- **No bundled C media libraries.** Tags are parsed with pure-Rust code, and `unsafe`
  code is forbidden in this project's crates.
- **Secrets stay in your keyring.** API keys are stored through the Secret portal, never
  in plain configuration files.
- **Supply-chain checks.** Every change runs [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny)
  against known vulnerabilities, licence rules and banned crates.
- **You control what leaves your machine.** Network access is used only for the
  services you enable (MusicBrainz, Cover Art Archive, and the AI endpoint you
  configure).

## Building from source

Requires [rustup](https://rustup.rs/). The repository pins its Rust version in
`rust-toolchain.toml` to match the Flatpak SDK, and rustup installs it automatically.

```sh
cargo build          # library crates and taggertuned-cli
cargo test
cargo run -p tagger-cli -- --version
```

The GTK desktop app (`crates/tagger-gtk`) is left out of the default build because it
needs GTK 4 and libadwaita development files. It will build inside the GNOME Flatpak SDK
once the Flatpak manifest lands.

### Repository layout

| Path | Contents |
|---|---|
| `crates/tagger-core` | Tag model, tag I/O, library scanning, Navidrome rules, changesets (no GUI, no network) |
| `crates/tagger-mb` | MusicBrainz and Cover Art Archive clients, release matching |
| `crates/tagger-ai` | OpenAI-compatible client and the propose-only assistant tools |
| `crates/tagger-cli` | The `taggertuned-cli` command-line tool |
| `crates/tagger-gtk` | The `taggertuned` GTK 4 / libadwaita desktop app |
| `legacy/` | The original C#/.NET Nickvision Tagger, kept for reference until the rewrite reaches parity |

## Versioning

TaggerTuned follows [Semantic Versioning](https://semver.org/) (`MAJOR.MINOR.PATCH`).
Until 1.0.0, minor releases may contain breaking changes; patch releases only fix bugs.

## Credits

TaggerTuned builds on [Nickvision Tagger](https://github.com/NickvisionApps/Tagger) by
Nicholas Logozzo and its contributors, including the translators who localised it
through Weblate. The last pre-rewrite state of the original code is tagged
`dotnet-final` in this repository.

TaggerTuned is an independent project. It isn't affiliated with or endorsed by
Nickvision, Navidrome or the MetaBrainz Foundation.

## License

TaggerTuned is released under the [MIT License](LICENSE), the same licence as the
original Nickvision Tagger. The original copyright notice (© 2021–2023 Nicholas
Logozzo) is kept in the licence file, as MIT requires, alongside the copyright for the
rewrite.
