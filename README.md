# rumzic
Music bot for Mumble servers, can play YouTube/SoundCloud, local files and internet radio. A rewrite of
[mumzic](https://github.com/iotku/mumzic) in Rust, see [below](#migrating-from-mumzic) if you're using that.

### Usage / Commands
See [USAGE.md](https://github.com/iotku/rumzic/blob/main/USAGE.md)

## Stereo Audio
Mumble Client 1.4.x or higher required:

![Headphones checkbox in Positional audio must be checked!](doc/headphones-option.png)

Enable the Headphones checkbox in the Audio Output settings of your Mumble client.

## Getting Started

### Server Requirements

For good audio quality you likely want to change the maximum bandwidth of your server to at least 96000 (`bandwidth=96000` in
the mumble-server (murmur) config).

### Docker Compose

> [!TIP]
> Using Docker Compose will ensure you have the correct dependencies!

Copy `.env-example` -> `.env` and fill out server information and credentials.

```bash
git clone https://github.com/iotku/rumzic
cd rumzic
cp .env-example .env
docker compose up
```

Rebuild the image to upgrade (e.g. after a git pull)

```bash
docker compose up --build
```

YouTube changes often, so an outdated yt-dlp is the most likely reason for links to stop working. The command above reuses the
version which was downloaded first, to update it without compiling the bot again use:

```bash
docker build --pull --no-cache-filter runtime -t rumzic .
docker compose up -d
```

Your configuration and playlist are kept in the `config` volume. The licenses of the software contained in the bot are in
`/app/licenses` inside of the image.

### Running directly

Requires ffmpeg and yt-dlp, see [Development](#development) for building it.

```bash
./rumzic --server mumble.example.com --username rumzic
```

### Server certificates

Many Mumble servers use a self-signed certificate, which is rejected by default. The bot then prints the fingerprint of the
certificate it received. Set `MUMZIC_CERT_SHA256` to accept only that certificate.

`MUMZIC_INSECURE=true` accepts any certificate instead, so somebody between the bot and the server could read your password.

### Options

Options are read from flags, the environment, or a `.env` file in the current directory, in this order.

| Flag            | Environment variable | Default             | Info |
|-----------------|----------------------|---------------------|------|
| `--server`      | `MUMZIC_SERVER`      | `localhost:64738`   | Address of the Mumble server |
| `--username`    | `MUMZIC_USER`        | `rumzic`            | |
| `--password`    | `MUMZIC_PASSWORD`    |                     | Prefer the variable, other users can see flags in the process list |
| `--certificate` | `MUMZIC_CERTIFICATE` |                     | Certificate of the bot (PEM), needed to register it on the server |
| `--key`         | `MUMZIC_KEY`         |                     | Its key (PEM), if it isn't in the certificate file |
| `--insecure`    | `MUMZIC_INSECURE`    | `false`             | Accept any server certificate |
| `--cert-sha256` | `MUMZIC_CERT_SHA256` |                     | Accept only the server certificate with this fingerprint |
| `--data-dir`    | `MUMZIC_DATA_DIR`    | `.`                 | Where `config.db` and `playlists/` are kept (Docker: `/config`) |
| `--media-db`    | `MUMZIC_MEDIA_DB`    | from `config.db`, normally `./media.db` | [Local music](#local-music), also used by `rumzic scan` (Docker: `/library/media.db`) |
| `--whitelist`   | `MUMZIC_WHITELIST`   | `whitelist.txt`     | [Allowed URLs](#allowed-urls) |
| `--web`         | `MUMZIC_WEB`         | `127.0.0.1:8080`    | Address of the [web interface](#web-interface), empty to disable it (Docker: `0.0.0.0:8080`) |
| `--web-password` | `MUMZIC_WEB_PASSWORD` |                   | Its password, prefer the variable |
| `--web-host`    | `MUMZIC_WEB_HOST`    |                     | Host name which works without a password, see [Tailscale](#tailscale) |
|                 | `RUST_LOG`           | `info`              | Log level, e.g. `debug` |

The bot reconnects by itself when it loses the connection, and continues with the interrupted track. It exits with status 0 when
it's stopped, kicked or banned, and with status 1 after errors such as a wrong password. The queue is saved when it
stops, and every 30 seconds in case it's killed. With systemd use `Restart=on-failure`,
so it doesn't rejoin after being kicked.

### Allowed URLs

Only URLs listed in `whitelist.txt` can be played, and searching requires `https://www.youtube.com/` to be one of them.
Start with a copy of the example, which allows YouTube and SoundCloud:

```bash
cp whitelist-example.txt whitelist.txt
```

Write them the way browsers copy them, so `%C3%A4` instead of `ä`, and `xn--` names for international domains.

An entry trusts the whole site, including wherever it redirects to. Those limited to a channel or video are a best effort,
as yt-dlp decides by itself what a URL refers to.

Docker uses the example if there is no `whitelist.txt` while building the image. Use the `reload` command after changing the file
when running outside of Docker, or rebuild the image otherwise.

## Web interface

Open <http://localhost:8080> on the computer running the bot. The left (or upper) panel has your music by folder, album or artist,
YouTube search results and playlists, and internet radio stations. The right (or lower) one is the queue. Everything can be done by
mouse, touch or keyboard, press `F1` for the keys.

Albums are kept apart by folder, so several versions of the same album don't get mixed up. Stations are saved in `radios.json` next to
`config.db`. While one is playing the queue is paused, skipping returns to it.

By default only programs on the same computer can connect. To allow others, set an address and a password:

```bash
MUMZIC_WEB=0.0.0.0:8080
MUMZIC_WEB_PASSWORD='password'
```

In Docker change `ports` in `docker-compose.yml` instead of `MUMZIC_WEB`. Browsers ask for a user name too, which can be anything.
The connection isn't encrypted, so use a reverse proxy with HTTPS over the internet. A host name instead of an IP address
only works together with a password, or if it's set as `MUMZIC_WEB_HOST`. `MUMZIC_WEB=` disables the web interface.

> [!WARNING]
> Without a password, everybody who can reach the address controls the bot.

Stations are opened by the bot, so whoever can use the web interface can make it connect to any address it can reach.

### Tailscale

`docker-compose.yml` has an optional [Tailscale](https://tailscale.com) service, which offers the web interface to your tailnet with
HTTPS. No port has to be opened. Only that service joins the tailnet: the bot doesn't, and connects to Mumble as before.

1. In the admin console, enable MagicDNS and HTTPS certificates on the DNS page, then create an auth key which isn't ephemeral.
2. Put the key into `tailscale.env`:
   ```bash
   TS_AUTHKEY=tskey-auth-...
   ```
3. Add the full name of the new machine to `.env`. Your tailnet's name is on the DNS page as well:
   ```bash
   MUMZIC_WEB_HOST=rumzic.example.ts.net
   ```
4. Run `docker compose --profile tailscale up -d` and open `https://rumzic.example.ts.net`. The first visit takes a while, as the
   certificate is requested then.
5. Disable key expiry for the machine in the admin console, otherwise it has to log in again after some months.

If the name was already taken the machine is called `rumzic-1` or similar, adjust `MUMZIC_WEB_HOST` to match.

To give others access, share this one machine with them instead of inviting them to your tailnet, so they can't see anything else of it.
With custom access rules, allow `autogroup:shared` to reach it on port 443. Everybody with access controls the bot. Setting
`MUMZIC_WEB_PASSWORD` asks for a password in addition.

If the computer running Docker is itself part of a tailnet, containers may be able to reach that through it. Restrict it with the
access rules if this matters.

## Local music

`rumzic scan` creates or updates `media.db`, the list of local files the bot can play. Without it only URLs will work.

```bash
rumzic scan --db media.db ~/Music
```

Run it once more after upgrading from a version without the web interface, as it adds the length and number of each track.

You can do this while the bot is running: a new file is written and then replaces the old one. The bot notices within 10 seconds,
or immediately with the `reload` command, and the web interface shows the changes.

New tracks are saved every 30 seconds during a scan, so you can already play them, and continue an interrupted scan by running it
again. Until it's done an album may be incomplete. Later scans only read files which are new, so changed tags aren't noticed.

### In Docker

Run `mkdir library`, then uncomment the volumes in `docker-compose.yml`. Music is expected in `/srv/music`, set `MUSIC_DIR` in `.env` if
it's elsewhere. Run `docker compose up -d`, then scan your music:

```bash
docker compose exec rumzic rumzic scan --db /library/media.db /music
```

> [!NOTE]
> Mount the directory containing `media.db`, not the file itself. Docker would keep showing the old file after an update.

The bot runs as user 1000, which has to be able to read your music and, for the command above, write to `library`.

If you scan on the host instead, the paths need to be changed to those inside of the container:

```bash
rumzic scan --db library/media.db --trim /srv/music --prefix /music /srv/music
```

## Migrating from mumzic

- Flags now start with two dashes, e.g. `--server` instead of `-server`. The variables in `.env` still work.
- The default username is `rumzic` instead of `gumble-bot`.
- Server certificates are verified. mumzic's `docker-compose.yml` used `-insecure`, see [Server certificates](#server-certificates).
- `config.db`, `playlists/`, `radios.json`, `whitelist.txt` and `media.db` are compatible, just copy them. Tracks whose paths aren't valid UTF-8 are ignored.
- `rumzic scan` replaces genMusicSQLiteDB. Its files still work, but it changes them in place, so avoid running it while the bot is
  using them.
- Docker: mount the directory containing `media.db` instead of the file, and music at the same path as before (`/app/Music`) unless
  you scan it again.
- Docker: the bot no longer runs as root, so its files need another owner. This copies them from the old volume, which is kept
  (`docker volume ls` shows the names, which depend on the directories you've used):

```bash
docker compose create --build
docker run --rm --user root --entrypoint sh -v mumzic_config:/old:ro -v rumzic_config:/config rumzic \
    -c 'cp -R /old/. /config/ && chown -R rumzic:rumzic /config'
docker compose up -d
```

## Development

With [Nix](https://nixos.org/) `nix develop` provides everything. Otherwise you'll need Rust (>=1.99), a C compiler, cmake and
protoc to build, as well as ffmpeg and yt-dlp to run it. libopus and SQLite are included.

<details>
<summary>Ubuntu (Debian / Apt)</summary>

```sh
sudo apt-get install build-essential cmake protobuf-compiler ffmpeg
```

The packaged yt-dlp is often too old, see [its installation instructions](https://github.com/yt-dlp/yt-dlp/wiki/Installation).

</details>

<details>
<summary>MacOS (Homebrew)</summary>

```sh
brew install cmake protobuf ffmpeg yt-dlp
```

</details>

Windows: Consider using Docker or WSL Ubuntu.

```bash
cargo build --release # creates target/release/rumzic
cargo test
```

Some tests need a real Mumble server and are ignored by default. To run them using Docker:

```bash
tests/server.sh start
cargo test --test protocol --test mumble --test e2e -- --ignored
tests/server.sh stop
```

## License

[MIT](LICENSE)
