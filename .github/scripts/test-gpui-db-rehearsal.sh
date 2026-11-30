#!/usr/bin/env bash
# Isolated fixture only; no VM endpoint, credentials, or real user data.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true ]]
backup=/opt/fabushi/gpui-rehearsal-backup.CiTest00
stage=/tmp/gpui-release.CiTest00
[[ ! -e "$backup" && ! -e "$stage" ]]
trap 'sudo rm -rf -- "$backup" "$stage"' EXIT
sudo install -d -m 0700 "$backup" "$backup/sqlite" "$backup/binaries" "$stage"
sudo sqlite3 "$backup/sqlite/gpui_telegram.db" 'CREATE TABLE mcp_servers_db (server_id TEXT PRIMARY KEY); INSERT INTO mcp_servers_db VALUES ("fixture");'
sudo sqlite3 "$backup/sqlite/fabushi_miniapp.db" 'CREATE TABLE fixture (value INTEGER); INSERT INTO fixture VALUES (1);'
sudo tee "$stage/gpui_telegram_server" >/dev/null <<'PY'
#!/usr/bin/python3
import http.server
import json
import os
import sqlite3
from pathlib import Path

assert os.getuid() != 0
assert not Path("/opt/fabushi/gpui-rehearsal-backup.CiTest00").exists()
assert not Path("/tmp/gpui-release.CiTest00").exists()
assert not Path("/run/systemd/private").exists()
import subprocess
assert len(subprocess.check_output(["/usr/sbin/ip", "-o", "link", "show"]).splitlines()) == 1

version = "2.1.9"
with sqlite3.connect(os.environ["DATABASE_URL"].removeprefix("sqlite://")) as db:
    assert db.execute("SELECT COUNT(*) FROM mcp_servers_db").fetchone() == (1,)
    if version != "1.6.4":
        db.execute("DROP TABLE mcp_servers_db")
        db.execute("CREATE TABLE mcp_servers_db (owner_user_id INTEGER, server_id TEXT, PRIMARY KEY(owner_user_id,server_id))")
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps({"status":"healthy","version":version}).encode())
http.server.HTTPServer(("127.0.0.1",int(os.environ["PORT"])), Handler).serve_forever()
PY
sudo tee "$stage/fabushi_miniapp_server" >/dev/null <<'PY'
#!/usr/bin/python3
import http.server
import sqlite3
import sys

assert sys.argv[1:4]==["--listen","127.0.0.1:18090","--db-path"]
with sqlite3.connect(sys.argv[4]) as db:
    assert db.execute("SELECT value FROM fixture").fetchone() == (1,)
    db.execute("INSERT INTO fixture VALUES (2)")
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")
http.server.HTTPServer(("127.0.0.1",18090), Handler).serve_forever()
PY
# The native backend installs a SIGTERM handler (unlike this fixture);
# match its exit behavior so the real control flow is exercised.
sudo sed -i '/^import json$/a import signal\nsignal.signal(signal.SIGTERM, lambda *_: exit(0))' "$stage/gpui_telegram_server"
sudo cp "$stage/gpui_telegram_server" "$backup/binaries/gpui_telegram_server"
sudo sed -i 's/^version = "2.1.9"$/version = "1.6.4"/' "$backup/binaries/gpui_telegram_server"
sudo cp "$stage/fabushi_miniapp_server" "$backup/binaries/fabushi_miniapp_server"
for binary in gpui_telegram_server fabushi_miniapp_server; do
  sudo chmod 0700 "$stage/$binary" "$backup/binaries/$binary"
done
sudo env GITHUB_ACTIONS=true /bin/bash .github/scripts/gpui-db-rehearsal.sh "$backup" "$stage" 1.6.4 2.1.9
test "$(sudo sqlite3 "$backup/sqlite/gpui_telegram.db" 'SELECT server_id FROM mcp_servers_db;')" = fixture
test "$(sudo sqlite3 "$backup/sqlite/fabushi_miniapp.db" 'SELECT COUNT(*) FROM fixture;')" = 1
if sudo env GITHUB_ACTIONS=true /bin/bash .github/scripts/gpui-db-rehearsal.sh "$backup" /tmp/not-allowed 1.6.4 2.1.9; then
  echo 'A non-staging path was incorrectly accepted' >&2
  exit 1
fi
