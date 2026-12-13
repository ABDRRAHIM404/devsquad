#!/usr/bin/env bash
# DevSquad: add Hermes Agent + OpenClaw as local team agents (Linux Mint).
# Run on YOUR PC. Keys/tokens are typed locally (hidden), stored only in
# local config files with 600 permissions. Never paste them in chat.
set -euo pipefail

echo "== DevSquad agents setup (Hermes + OpenClaw) =="
free -h | head -2 || true
echo "Note: both agents + DevSquad share this PC. On a weak EliteBook,"
echo "run ONE heavy agent at a time; browser tools are the RAM hog."
echo

read -r -p "Install Hermes Agent? [y/N] " DO_HERMES
read -r -p "Install OpenClaw? [y/N] " DO_CLAW

if [[ "${DO_HERMES,,}" == "y" ]]; then
  # Official installer; --skip-browser keeps it light on weak hardware.
  curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash -s -- --skip-browser || \
  curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash
  export PATH="$HOME/.local/bin:$PATH"
  hermes --version || true
  echo
  echo "Hermes model: run 'hermes model', choose NVIDIA NIM (or custom"
  echo "OpenAI-compatible), base URL https://integrate.api.nvidia.com/v1"
  echo "Model suggestion (free, fast): nvidia/nemotron-3.5-lightning-30b-a3b"
  echo "or minimaxai/minimax-m3.1-flash. Paste your NEW NVIDIA key there only."
  echo "Web search: run 'hermes tools', select Tavily, paste Tavily key there"
  echo "(stored in ~/.hermes/.env). Keyless Tavily also works, lower limits."
  echo
  echo "DevSquad MCP for Hermes: first create agent 'Hermes' in DevSquad UI,"
  echo "add it to the project, copy its token, then run:"
  echo "  hermes mcp add devsquad --command $HOME/devsquad --args mcp-stdio"
  echo "and put DEVSQUAD_TOKEN=<token> in ~/.hermes/.env (chmod 600)."
  echo "HTTP alternative: hermes mcp add devsquad --url http://127.0.0.1:8787/mcp --auth header"
fi

if [[ "${DO_CLAW,,}" == "y" ]]; then
  curl -fsSL https://openclaw.ai/install.sh | bash
  export PATH="$HOME/.local/bin:$HOME/.npm-global/bin:$PATH"
  openclaw --version || true
  echo
  echo "OpenClaw: run 'openclaw onboard' (keep gateway on loopback only,"
  echo "never funnel it). Model: NVIDIA / custom OpenAI-compatible,"
  echo "base URL https://integrate.api.nvidia.com/v1, same model as above,"
  echo "paste your NEW NVIDIA key in onboarding only."
  echo "Web search: enable Tavily in onboarding/tools, paste Tavily key there."
  echo "Security: keep exec approvals ON (ask mode), sandbox on if offered."
  echo
  echo "DevSquad MCP for OpenClaw: create agent 'OpenClaw' in DevSquad UI,"
  echo "add it to the project, copy its token, then:"
  echo "  openclaw mcp add devsquad --command $HOME/devsquad --arg mcp-stdio"
  echo "with DEVSQUAD_TOKEN=<token> in the server env (openclaw mcp doctor"
  echo "devsquad --probe to verify). HTTP alternative:"
  echo "  openclaw mcp add devsquad --url http://127.0.0.1:8787/mcp --transport streamable-http"
  echo "with Authorization: Bearer <token> header via secret mechanism."
fi

echo
echo "Rules for both: tokens/keys local only, DevSquad admin (8787) never"
echo "funneled, each agent gets its OWN DevSquad token, Astro is team head,"
echo "questions for Abderrahim go in #general."
echo "Test: ask each agent to post 'hello' in DevSquad #general via MCP."
