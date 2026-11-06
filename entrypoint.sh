#!/bin/sh
# Brings up the WireGuard tunnel (when WG_CONFIG_FILE is set) with a kill
# switch, then runs torrent-mcp as nobody with every torrent socket bound to
# the tunnel.
#
# Kill switch: only the tunnel, loopback, private networks (the swarm overlay
# that /mcp and /metrics are reached over) and the WireGuard endpoint itself
# may leave the container. If the tunnel drops, torrent traffic has nowhere to
# go instead of falling back to the home IP.
set -eu

if [ -n "${WG_CONFIG_FILE:-}" ]; then
  # DNS= needs resolvconf, which a container doesn't have; lookups go to
  # docker's resolver instead (tracker names only, never peer traffic).
  umask 077
  grep -viE '^[[:space:]]*DNS[[:space:]]*=' "$WG_CONFIG_FILE" > /etc/wireguard/wg0.conf

  # The endpoint the tunnel itself talks to, e.g. "Endpoint = 1.2.3.4:51820".
  endpoint=$(sed -n 's/^[[:space:]]*Endpoint[[:space:]]*=[[:space:]]*//p' /etc/wireguard/wg0.conf | head -n1)
  ep_host=${endpoint%:*}
  ep_port=${endpoint##*:}
  [ -n "$ep_host" ] && [ -n "$ep_port" ] || { echo "no Endpoint in $WG_CONFIG_FILE" >&2; exit 1; }

  case "$ep_host" in
    *[!0-9.]*) echo "Endpoint must be an IPv4 address (the kill switch allows only it), got $ep_host" >&2; exit 1 ;;
  esac

  iptables -F OUTPUT
  iptables -A OUTPUT -o lo -j ACCEPT
  iptables -A OUTPUT -o wg0 -j ACCEPT
  # The swarm overlay: answers to /mcp and /metrics, DNS from docker.
  for net in 10.0.0.0/8 172.16.0.0/12 192.168.0.0/16; do
    iptables -A OUTPUT -d "$net" -j ACCEPT
  done
  iptables -A OUTPUT -p udp -d "$ep_host" --dport "$ep_port" -j ACCEPT
  iptables -P OUTPUT DROP
  # The session is IPv4 only; no IPv6 at all.
  ip6tables -F OUTPUT 2>/dev/null || true
  ip6tables -P OUTPUT DROP 2>/dev/null || true

  wg-quick up wg0
  export BIND_DEVICE=wg0
fi

# The service runs as nobody; mounted volumes start out root-owned.
mkdir -p "${DOWNLOAD_DIR:-/downloads}" "${STATE_DIR:-/state}"
chown nobody:nobody "${DOWNLOAD_DIR:-/downloads}" "${STATE_DIR:-/state}"

exec su-exec nobody:nobody /usr/local/bin/torrent-mcp "$@"
