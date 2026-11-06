#!/bin/sh
# Brings up the WireGuard tunnel (when WG_CONFIG_FILE is set) with a kill
# switch and DNS through the tunnel, then runs torrent-mcp as PUID:PGID
# (default nobody) with every torrent socket bound to the tunnel.
#
# Kill switch: only the tunnel, loopback, private networks (the swarm overlay
# that /mcp and /metrics are reached over) and the WireGuard endpoint itself
# may leave the container. If the tunnel drops, torrent traffic has nowhere to
# go instead of falling back to the home IP.
#
# The tunnel is set up by hand rather than with wg-quick: wg-quick always
# writes net.ipv4.conf.all.src_valid_mark, and /proc/sys is read-only in a
# container (compose sets that sysctl instead), and it wants resolvconf for DNS=.
#
# DNS: the config's DNS servers replace docker's resolver, so lookups (trackers,
# search, .torrent URLs) go through the tunnel too, and fail when it is down.
# torrent-mcp needs no swarm service names.
set -eu

conf_value() { # first value of key $1 in the config, e.g. "Endpoint"
  sed -n "s/^[[:space:]]*$1[[:space:]]*=[[:space:]]*//Ip" "$WG_CONFIG_FILE" | head -n1 | tr -d '\r'
}

if [ -n "${WG_CONFIG_FILE:-}" ]; then
  [ "$(cat /proc/sys/net/ipv4/conf/all/src_valid_mark)" = 1 ] || {
    echo "set the sysctl net.ipv4.conf.all.src_valid_mark=1 on the container" >&2; exit 1; }

  endpoint=$(conf_value Endpoint)
  ep_host=${endpoint%:*}
  ep_port=${endpoint##*:}
  [ -n "$ep_host" ] && [ -n "$ep_port" ] || { echo "no Endpoint in $WG_CONFIG_FILE" >&2; exit 1; }
  # A hostname is resolved now, while DNS still works; the kill switch then
  # allows exactly that address.
  case "$ep_host" in
    *[!0-9.]*)
      ip=$(getent ahostsv4 "$ep_host" | awk 'NR == 1 {print $1}')
      [ -n "$ip" ] || { echo "cannot resolve the WireGuard endpoint $ep_host" >&2; exit 1; }
      echo "endpoint $ep_host is $ip"
      ep_host=$ip ;;
  esac
  # IPv4 tunnel addresses only (the session is IPv4 only).
  addresses=$(conf_value Address | tr ',' '\n' | tr -d ' ' | grep -E '^[0-9.]+/[0-9]+$' || true)
  [ -n "$addresses" ] || { echo "no IPv4 Address in $WG_CONFIG_FILE" >&2; exit 1; }

  # What `wg` itself understands: the config minus wg-quick's own keys, with
  # the endpoint as an address.
  umask 077
  grep -viE '^[[:space:]]*(Address|DNS|MTU|Table|SaveConfig|PreUp|PostUp|PreDown|PostDown)[[:space:]]*=' "$WG_CONFIG_FILE" \
    | sed -E "s/^([[:space:]]*Endpoint[[:space:]]*=[[:space:]]*).*/\1$ep_host:$ep_port/I" > /tmp/wg0.conf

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

  # What wg-quick does for AllowedIPs = 0.0.0.0/0: everything not marked as
  # the tunnel's own packets goes to table 51820, whose default route is wg0;
  # more specific routes in main (the overlay networks) still win.
  ip link add wg0 type wireguard
  wg setconf wg0 /tmp/wg0.conf
  rm -f /tmp/wg0.conf
  for a in $addresses; do ip -4 address add "$a" dev wg0; done
  ip link set mtu 1420 up dev wg0
  wg set wg0 fwmark 51820
  ip -4 route add 0.0.0.0/0 dev wg0 table 51820
  ip -4 rule add not fwmark 51820 table 51820
  ip -4 rule add table main suppress_prefixlength 0
  echo "wg0 up via $ep_host:$ep_port"
  export BIND_DEVICE=wg0

  dns=$(conf_value DNS | tr ',' '\n' | tr -d ' ' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' || true)
  if [ -n "$dns" ]; then
    # resolv.conf is a bind mount: rewrite it in place.
    printf 'nameserver %s\n' $dns > /etc/resolv.conf
    echo "DNS via the tunnel: $(echo $dns)"
  else
    echo "no DNS = in $WG_CONFIG_FILE: name lookups use docker's resolver, outside the tunnel" >&2
  fi
fi

# The service runs as PUID:PGID (e.g. the owner of the media library); mounted
# volumes may start out root-owned or belong to an earlier user.
user="${PUID:-65534}:${PGID:-65534}"
download="${DOWNLOAD_DIR:-/downloads}"
incomplete="${INCOMPLETE_DIR:-$download/incomplete}"
mkdir -p "$download" "$incomplete" "${STATE_DIR:-/state}"
chown "$user" "$download"
chown -R "$user" "$incomplete" "${STATE_DIR:-/state}"

# Files must be readable by whoever serves them (Jellyfin, File Browser).
umask "${UMASK:-022}"
exec su-exec "$user" /usr/local/bin/torrent-mcp "$@"
