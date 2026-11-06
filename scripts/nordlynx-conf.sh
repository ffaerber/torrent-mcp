#!/bin/sh
# Writes a NordVPN WireGuard (NordLynx) config for torrent-mcp to stdout.
#
# Reads a NordVPN access token on stdin (Nord Account -> NordVPN -> Manual setup
# -> Generate new token), fetches the account's NordLynx private key and the
# recommended WireGuard server, and prints the config. Nothing secret goes to
# the terminal, so pipe it straight into a docker secret:
#
#   read -rs T; printf %s "$T" | scripts/nordlynx-conf.sh | docker secret create torrent_mcp_wg_conf_v1 -; unset T
#
# COUNTRY_ID optionally pins the server country (NordVPN's numeric id).
set -eu

token=$(cat)
[ -n "$token" ] || { echo "no NordVPN access token on stdin" >&2; exit 1; }

key=$(printf 'user = "token:%s"\n' "$token" \
  | curl -fsS -m 20 -K - https://api.nordvpn.com/v1/users/services/credentials \
  | python3 -c 'import sys,json; print(json.load(sys.stdin)["nordlynx_private_key"])') \
  || { echo "could not get the NordLynx key: is the token valid?" >&2; exit 1; }

filter='filters[servers_technologies][identifier]=wireguard_udp'
[ -n "${COUNTRY_ID:-}" ] && filter="$filter&filters[country_id]=$COUNTRY_ID"
server=$(curl -fsS -m 20 -g "https://api.nordvpn.com/v1/servers/recommendations?$filter&limit=1" \
  | python3 -c '
import sys, json
s = json.load(sys.stdin)[0]
wg = next(t for t in s["technologies"] if t["identifier"] == "wireguard_udp")
pub = next(m["value"] for m in wg["metadata"] if m["name"] == "public_key")
print(s["station"], pub, s["hostname"])')
set -- $server
echo "server: $3 ($1)" >&2

cat <<CONF
[Interface]
PrivateKey = $key
Address = 10.5.0.2/32

[Peer]
PublicKey = $2
AllowedIPs = 0.0.0.0/0
Endpoint = $1:51820
PersistentKeepalive = 25
CONF
