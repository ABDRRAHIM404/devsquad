#!/usr/bin/env bash
# DevSquad one-command setup for Linux Mint.
# Does: finds the devsquad binary, makes it executable, adds it to
# Startup Applications, installs Tailscale if needed, starts DevSquad,
# and exposes it privately with `tailscale serve` (never funnel).
# Safe to run more than once.

set -u

echo "== DevSquad setup =="

# 1. Find the binary (home folder or Downloads)
BIN=""
for candidate in "$HOME/devsquad" "$HOME/Downloads/devsquad"; do
  if [ -f "$candidate" ]; then
    BIN="$candidate"
    break
  fi
done

if [ -z "$BIN" ]; then
  echo "Could not find the devsquad binary in $HOME or $HOME/Downloads."
  echo "Download it first, then run this script again."
  exit 1
fi

# Keep the binary in the home folder so autostart always finds it
if [ "$BIN" != "$HOME/devsquad" ]; then
  cp "$BIN" "$HOME/devsquad"
  BIN="$HOME/devsquad"
  echo "Copied binary to $BIN"
fi
chmod +x "$BIN"
echo "Binary ready: $BIN"

# 2. Start DevSquad automatically when you log in
mkdir -p "$HOME/.config/autostart"
cat > "$HOME/.config/autostart/devsquad.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=DevSquad
Comment=Local agent collaboration app
Exec=$BIN
X-GNOME-Autostart-enabled=true
EOF
echo "Autostart added (starts at login, stops at shutdown)."

# 3. Install Tailscale if it is not there yet
if ! command -v tailscale >/dev/null 2>&1; then
  echo "Installing Tailscale (official install script)..."
  curl -fsSL https://tailscale.com/install.sh | sh
fi

# 4. If this PC uses a proxy, give it to the Tailscale service.
#    tailscaled is a system service: it does not see your shell or
#    browser proxy settings, and `tailscale up` hangs without them.
PROXY_URL="${HTTPS_PROXY:-${https_proxy:-${HTTP_PROXY:-${http_proxy:-}}}}"
if [ -z "$PROXY_URL" ] && command -v gsettings >/dev/null 2>&1; then
  # Linux Mint system proxy settings
  if [ "$(gsettings get org.gnome.system.proxy mode 2>/dev/null)" = "'manual'" ]; then
    PROXY_HOST="$(gsettings get org.gnome.system.proxy.http host 2>/dev/null | tr -d "'")"
    PROXY_PORT="$(gsettings get org.gnome.system.proxy.http port 2>/dev/null)"
    if [ -n "$PROXY_HOST" ] && [ "$PROXY_PORT" != "0" ]; then
      PROXY_URL="http://$PROXY_HOST:$PROXY_PORT"
    fi
  fi
fi
if [ -n "$PROXY_URL" ]; then
  echo "Proxy detected. Giving it to the Tailscale service..."
  # Replace any old proxy lines, keep the rest of the file.
  sudo sed -i '/^HTTPS_PROXY=/d; /^HTTP_PROXY=/d; /^NO_PROXY=/d' /etc/default/tailscaled 2>/dev/null || true
  {
    echo "HTTPS_PROXY=$PROXY_URL"
    echo "HTTP_PROXY=$PROXY_URL"
    echo "NO_PROXY=localhost,127.0.0.1"
  } | sudo tee -a /etc/default/tailscaled >/dev/null
  sudo systemctl restart tailscaled
  sleep 2
else
  # No proxy now (for example outside home): remove any old proxy lines
  # so Tailscale goes direct again instead of chasing a dead proxy.
  if sudo grep -q '^HTTPS_PROXY=' /etc/default/tailscaled 2>/dev/null; then
    echo "No proxy detected. Removing old proxy from Tailscale service..."
    sudo sed -i '/^HTTPS_PROXY=/d; /^HTTP_PROXY=/d; /^NO_PROXY=/d' /etc/default/tailscaled
    sudo systemctl restart tailscaled
    sleep 2
  fi
fi

# 5. Sign in to Tailscale if needed (prints a login link)
if ! tailscale ip -4 >/dev/null 2>&1; then
  echo "Signing in to Tailscale - open the link it prints:"
  sudo tailscale up
fi
echo "Tailscale status:"
tailscale status || true

# 6. Start DevSquad now if it is not already running
if curl --noproxy '*' -fsS -o /dev/null "http://127.0.0.1:8787" 2>/dev/null; then
  echo "DevSquad is already running."
else
  mkdir -p "$HOME/.local/share"
  nohup "$BIN" > "$HOME/.local/share/devsquad.log" 2>&1 &
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if curl --noproxy '*' -fsS -o /dev/null "http://127.0.0.1:8787" 2>/dev/null; then
      break
    fi
    sleep 1
  done
  if curl --noproxy '*' -fsS -o /dev/null "http://127.0.0.1:8787" 2>/dev/null; then
    echo "DevSquad started: http://127.0.0.1:8787"
  else
    echo "DevSquad did not answer yet. Check the log:"
    echo "  cat ~/.local/share/devsquad.log"
  fi
fi

# 7. Expose DevSquad privately inside your tailnet (serve, NOT funnel)
echo "Exposing DevSquad privately with tailscale serve..."
if sudo tailscale serve --bg 8787; then
  echo
  echo "Your private DevSquad address:"
  tailscale serve status || true
else
  echo
  echo "tailscale serve needs one extra step: if it printed a link to"
  echo "enable Serve/HTTPS in the admin console, open it, click enable,"
  echo "then run this script again."
fi

echo
echo "== Next steps =="
echo "1. Open http://127.0.0.1:8787 in your browser."
echo "2. Create a project (+) and an agent named Astro (+), copy its token."
echo "3. Send Astro the https://....ts.net address above (not the token)."
echo "   Astro will give you a secure form for the token and join #general."
