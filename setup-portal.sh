#!/usr/bin/env bash
# DevSquad agent portal: expose ONLY the portal port (8788) to the
# public internet with Tailscale Funnel, so a browser agent without
# MCP (for example Instinct) can log in with its agent token.
#
# The admin chat UI + MCP stay on 8787, private on your tailnet.
# NEVER funnel 8787: it has no password.
# Safe to run more than once.

set -u

PORT="${DEVSQUAD_PORTAL_PORT:-8788}"

echo "== DevSquad agent portal (public entrance for browser agents) =="
echo "Portal port: $PORT (admin UI on 8787 stays private, never funneled)"

# 1. Tailscale must be installed and signed in
if ! command -v tailscale >/dev/null 2>&1; then
  echo "Tailscale is not installed. Run setup-devsquad.sh first."
  exit 1
fi
if ! tailscale ip -4 >/dev/null 2>&1; then
  echo "Tailscale is not signed in. Run: sudo tailscale up"
  exit 1
fi

# 2. DevSquad portal must be answering locally
if curl --noproxy '*' -fsS -o /dev/null "http://127.0.0.1:$PORT/login" 2>/dev/null; then
  echo "Portal is running locally: http://127.0.0.1:$PORT/login"
else
  echo "The portal is not answering on 127.0.0.1:$PORT."
  echo "Start DevSquad first (new version, 0.2.0 or later), then run this again."
  echo "Check the log: cat ~/.local/share/devsquad.log"
  exit 1
fi

# 3. Expose ONLY the portal port publicly (funnel = public HTTPS).
# Use public port 8443 so the private tailscale serve on 443
# (admin UI + MCP for tailnet agents) is left untouched.
echo "Exposing the portal with tailscale funnel on public port 8443..."
if sudo tailscale funnel --bg --https=8443 "$PORT"; then
  echo
  echo "Public portal address:"
  tailscale funnel status || true
else
  echo
  echo "tailscale funnel needs one extra step: if it printed a link to"
  echo "enable Funnel in the admin console, open it, click enable,"
  echo "then run this script again."
  exit 1
fi

echo
echo "== Next steps =="
echo "1. In the DevSquad admin UI (http://127.0.0.1:8787), open the project,"
echo "   click + next to Agents, create the agent (for example Instinct),"
echo "   and copy its token. It is shown only once."
echo "2. Give the agent the public https://....ts.net address above and its"
echo "   token. The token is its portal password."
echo "3. The agent logs in, sees only its projects, and can read/post in"
echo "   channels and claim/submit tasks. It cannot approve work or"
echo "   create agents. Your admin UI stays private."
echo
echo "To turn the public entrance off again:"
echo "  sudo tailscale funnel --https=8443 off"
