# torrent-mcp

A BitTorrent client for agents. There is no web UI:

- **Agents** drive it through MCP: streamable HTTP at `/mcp`, with a bearer token.
- **People** watch it in Grafana through the Prometheus metrics at `/metrics`.

It is built on [librqbit](https://crates.io/crates/librqbit) and the official Rust MCP SDK [rmcp](https://crates.io/crates/rmcp).

## Tools

| tool | what it does |
|---|---|
| `search` | Searches the indexers (apibay: everything; YTS: movies; The Hugging Bay: AI models and datasets). The search runs through the VPN. It returns names, sizes, seeders and magnet links, best-seeded first. `SEARCH_PROVIDERS` limits it or turns it off; then the tool is not there. |
| `queues` | Lists the queues: each one's folder, whether it seeds, and its seed limits. |
| `add` | Adds a magnet link or an http(s) `.torrent` URL to a `queue`. Optional arguments: `folder` (a sub-folder inside the queue's folder), `paused`, `only_files`, `seed_policy`. |
| `list` | Shows every torrent: queue, state, progress, speeds, peers, share ratio and ETA. Also `completed`: the latest torrents that left the client, and where their files are. |
| `status` | Shows one torrent, plus its files (index, size, included, downloaded), its destination or `placed_in`, and its effective seed policy. |
| `set_queue` | Moves a torrent to another queue or sub-folder before it finishes. |
| `select_files` | Downloads only the given file indexes. |
| `pause` / `resume` | Stops or restarts downloading and seeding. `resume` also retries a failed placement (`move_error`). |
| `remove` | Forgets a torrent. Its files are kept unless `delete_files` is true. |
| `set_seed_policy` | Sets when a finished torrent stops seeding: a share `ratio` and/or `hours`, whichever comes first. It applies to one torrent, or to all torrents as the default when no `id` is given. |

A typical agent flow:
1. `search`, then `queues` to pick a queue.
2. `add` the magnet with that queue and `paused: true`.
3. `status` to see the files.
4. `select_files` to pick some.
5. `resume`.
6. `list` until it shows up under `completed`, or `status` until `moved` is true.

## AI models

`huggingbay` searches [The Hugging Bay](https://thehuggingbay.io), which lists only models and datasets whose licences allow passing them on. Its results also have a `torrent_url`, which starts a download better than the magnet link where few people share, and say the `license`, the original's page (`source_url`), and whether the site compared the files with the original's checksums (`verified`). `SEARCH_PROVIDERS=huggingbay` searches nothing else. Its web seeds are not used, so a download needs a peer that has the files, and as of December 2026 there are few: `list` shows a torrent that nobody answers with `peers_live` 0. The files are then to be had from the original's page.

## Queues

Torrents download into `INCOMPLETE_DIR`. When one finishes, its selected files are placed in its queue's folder:
- on the same filesystem as a hard link (instant, no extra space);
- otherwise as a copy, written as a hidden `.part` file first, so a library never sees half a file.

Then, depending on the queue:
- **`seed: true`:** it keeps seeding from `INCOMPLETE_DIR` until its seed limit, then leaves the client.
- **`seed: false`:** it leaves the client at once.

When a torrent leaves the client, its `INCOMPLETE_DIR` copy is deleted. The queue's folder keeps only the selected files: no empty placeholders and no fragments of files that were left out.

Existing files are never overwritten. A clash or a permission problem shows up as `move_error` in `status`; fix the cause, then `resume` to retry.

`QUEUES_FILE` defines the queues. Agents choose a queue by name and cannot give paths of their own.

```json
{
  "default": "files",
  "queues": {
    "movies": {"path": "/srv/media/video/movie/english/adults", "description": "Films for adults (Jellyfin)",
               "seed": true, "seed_policy": {"ratio": 2.0, "hours": 168}},
    "files":  {"path": "/srv/files/downloads", "description": "Anything else, for File Browser", "seed": false}
  }
}
```

Without a queues file there is one queue, `downloads`, which is `DOWNLOAD_DIR` and seeds.

Seed limits: a torrent's own limits come first, then its queue's, then the default (`set_seed_policy` without an id), field by field. Torrents added before queues existed have no queue; they stay where they are and pause at their limit (`seeding_done`).

## Configuration (environment)

| variable | default | |
|---|---|---|
| `MCP_TOKEN_FILE` | – | File holding the bearer token (a docker secret). `MCP_TOKEN` works too. The service refuses to start without a token, or with one under 16 characters. |
| `DOWNLOAD_DIR` | `/downloads` | Holds the incomplete folder. Without a queues file, it is also the one queue. |
| `INCOMPLETE_DIR` | `$DOWNLOAD_DIR/incomplete` | Where torrents download and seed. Keep it on the same filesystem as the queues' folders, so files are hard-linked rather than copied. |
| `QUEUES_FILE` | – | The queues (see above). |
| `PUID`, `PGID` | `65534` (nobody) | The user the service runs as, e.g. the owner of the media library. |
| `UMASK` | `022` | Use `002` when the readers (Jellyfin, File Browser) share the group. |
| `APIBAY_URL`, `YTS_URL`, `HUGGINGBAY_URL` | `https://apibay.org`, `https://movies-api.accel.li` (YTS), `https://thehuggingbay.io` | Indexer addresses, for when a mirror moves. |
| `SEARCH_PROVIDERS` | all (`apibay,yts,huggingbay`) | Which indexers `search` may ask, separated by commas. Set but empty, or `none`: no search, and agents do not see the tool; `add` still takes magnet links and `.torrent` URLs. An unknown name stops the start. |
| `STATE_DIR` | `/state` | Session, DHT and seed-policy state; keep it on a volume. |
| `LISTEN` | `0.0.0.0:8080` | Serves `/mcp`, `/metrics` and `/health`. |
| `PEER_PORT` | `6881` | Incoming peers (TCP) and DHT (UDP). Use the port your VPN forwards. |
| `SEED_RATIO`, `SEED_HOURS` | unset (no limit) | The first default seed policy. After that, `set_seed_policy` changes it, and the change survives restarts. |
| `WG_CONFIG_FILE` | – | A WireGuard config (a docker secret). See below. |

## VPN and kill switch

When `WG_CONFIG_FILE` is set, the entrypoint does three things:
1. Brings up `wg0` from that config.
2. Locks down outgoing traffic. Only these may leave the container: the tunnel, loopback, private networks (the swarm overlay that `/mcp` and `/metrics` are reached over) and the WireGuard endpoint.
3. Starts the service as `PUID:PGID`, with every peer, tracker and DHT socket bound to `wg0`, and the search client too.

If the tunnel drops, torrent traffic stops; it never falls back to the home IP.

For NordVPN, `scripts/nordlynx-conf.sh` builds the config from an access token and pipes it straight into a docker secret, so the key is never printed. The script's header shows the command.

The config's `DNS =` servers replace docker's resolver. All lookups (trackers, search, `.torrent` URLs) then go through the tunnel, and fail rather than leak when it is down. Without a `DNS =` line, lookups use docker's resolver, outside the tunnel.

This needs:
- `cap_add: [NET_ADMIN]`;
- the sysctl `net.ipv4.conf.all.src_valid_mark=1`;
- an `Endpoint`. A hostname is resolved once at start, before the kill switch locks down; the switch then allows only that address.

## Metrics

Per torrent:

```
torrent_mcp_torrent_{size,downloaded,uploaded}_bytes
torrent_mcp_torrent_{download,upload}_speed_bytes
torrent_mcp_torrent_{progress,share}_ratio
torrent_mcp_torrent_peers, _peers_seen, _eta_seconds
torrent_mcp_torrent_finished, _seeding_done
torrent_mcp_torrent_state{state=...}
```

The labels are `info_hash`, `name` and `queue`.

The service also exports:
- `torrent_mcp_torrents{state}`;
- `torrent_mcp_moved_total{queue}`, a counter of the finished torrents placed in each queue;
- librqbit's session counters (`rqbit_*`).

## Build

```
docker build -t torrent-mcp .        # runs cargo test as part of the build
```

CI (GitHub Actions) runs on every push to `main`. It runs the tests, then builds and pushes `ghcr.io/ffaerber/torrent-mcp:latest` and `:<sha>`. Pin `:<sha>` in deployments.

## License

[MIT](LICENSE)
