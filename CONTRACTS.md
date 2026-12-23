# Module contracts

`src/types.rs` holds the traits between modules. Doc comments there and on the public items of each `mod.rs` are the
specification. Modules only depend on `types`, except where listed.

| Module | Implements | Uses |
|---|---|---|
| `mumble` | `AudioSink`, `Server` | |
| `audio` | `StreamFactory` | `ytdlp::{is_url, stream_args}` |
| `player` | `Playback` | |
| `ytdlp` | `Lookup` | |
| `store` | | |
| `library` | `Catalog` | |
| `scan` | | `library::schema` |
| `stations` | | `ytdlp::is_url` |
| `web` | | `player`, `library`, `stations`, `ytdlp`, `chat::artwork` |
| `chat` | | `ytdlp::is_url` |
| `app`, `main` | `Announcer`, `Admin` | everything |

## Rules

- State is owned by a single task or a short, never-await-while-held `std::sync` lock. No global state.
- Nothing reachable from chat may panic, block a runtime thread for long, or grow without bounds.
- Everything not written by us is plain text and must be escaped before it goes into HTML: titles, tags, errors, names.
- The web interface never shows text as HTML, never returns paths outside of the library, and needs the checks in `web/guard.rs`
  for every request.
- Child processes are always killed and reaped, their output is always drained, and `--` precedes untrusted arguments.
- Commands have a timeout if they wait for another program or the network.
- Use `tracing` for logs. Never log the server password.
- No `unsafe`, no new dependencies without agreement.
- Comments explain why, not what. Tests check behavior, not implementation, and don't need the network. Tests which
  need the server from `tests/server.sh` are `#[ignore]`d.

## Licensing

rumzic is MIT. Don't copy or translate code from gumble (MPL-2.0) or other projects.
