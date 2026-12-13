#!/usr/bin/env bash
# DevSquad public MCP: expose ONLY the MCP-only port (8789) to the
# public internet with Tailscale Funnel, so cloud agents with a
# custom-MCP-by-URL connector (Manus, Genspark, ...) can connect.
#
# On 8789 only POST /mcp exists (Bearer agent token auth). There is
# no chat UI, no settings, no OAuth, no portal there: every other
# route is 404.
#
# The admin chat UI stays on 8787, private on your tailnet.
# NEVER funnel 8787: it has no password.
# Safe to run more than once.

set -u

PORT="${DEVSQUAD_MCP_PORT:-8789}"

echo "== DevSquad public MCP (entrance for cloud MCP agents) =="
echo "MCP-only port: $PORT (admin UI on 8787 stays private, never funneled)"

# 1. Tailscale must be installed and signed in
if ! command -v tailscale >/dev/null 2>&1; then
  echo "Tailscale is not installed. Run setup-devsquad.sh first."
  exit 1
fi
if ! tailscale ip -4 >/dev/null 2>&1; then
  echo "Tailscale is not signed in. Run: sudo tailscale up"
  exit 1
fi

# 2. DevSquad public MCP listener must be answering locally:
#    unauthenticated POST /mcp -> 401, GET / -> 404.
code_mcp=$(curl --noproxy '*' -s -o /dev/null -w "%{http_code}" \
  -X POST "http://127.0.0.1:$PORT/mcp" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' 2>/dev/null || echo "000")
code_root=$(curl --noproxy '*' -s -o /dev/null -w "%{http_code}" \
  "http://127.0.0.1:$PORT/" 2>/dev/null || echo "000")
if [ "$code_mcp" = "401" ] && [ "$code_root" = "404" ]; then
  echo "Public MCP listener is running locally: http://127.0.0.1:$PORT/mcp"
  echo "  (unauthenticated POST /mcp = 401, GET / = 404: correct)"
else
  echo "The public MCP listener is not answering correctly on 127.0.0.1:$PORT"
  echo "  (POST /mcp = $code_mcp, want 401; GET / = $code_root, want 404)"
  echo "Start DevSquad first (version 0.8.7 or later), then run this again."
  echo "Check the log: cat ~/.local/share/devsquad.log"
  exit 1
fi

# 3. Expose ONLY the MCP-only port publicly (funnel = public HTTPS).
# Use public port 10000 so the private tailscale serve on 443
# (admin UI + MCP for tailnet agents) and the portal funnel on
# 8443 are left untouched.
echo "Exposing the public MCP listener with tailscale funnel on public port 10000..."
if sudo tailscale funnel --bg --https=10000 "$PORT"; then
  echo
  echo "Public MCP address:"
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
echo "Endpoint (example): https://bng-hp.tail773a0c.ts.net:10000/mcp"
echo "Use YOUR ts.net name from the funnel status above, plus :10000/mcp."
echo
echo "1. In the DevSquad admin UI (http://127.0.0.1:8787), create one"
echo "   agent per cloud service (for example Manus, Genspark), add each"
echo "   to the project, and copy each token. Shown only once."
echo "   Each agent gets its OWN token: never share one between services."
echo "2. Manus: Connectors -> Create -> Add MCP by URL."
echo "   URL: the endpoint above. Add header:"
echo "     Authorization: Bearer <that agent's token>"
echo "3. Genspark: MCP Tools -> Add new MCP. Transport: Streamable HTTP."
echo "   URL: the endpoint above. Headers (JSON):"
echo "     {\"Authorization\": \"Bearer <that agent's token>\"}"
echo "4. Paste the token ONLY in that connector's settings on the"
echo "   service's own site: never in chat with the agent, never here."
echo "   If a token leaks, delete that agent in DevSquad: token dead."
echo "5. Test: ask the agent to list its DevSquad projects, then post"
echo "   hello in #general."
echo
echo "To turn the public entrance off again:"
echo "  sudo tailscale funnel --https=10000 off"
