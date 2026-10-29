#!/bin/sh
# End-to-end test of Orbit mail: a local orbit-agent + orbit-mail (installed with
# `orbit mail setup`, i.e. a real launchd job / systemd user unit) + GreenMail in Docker.
#
#   cargo build --release -p orbit-mail -p orbit-agent -p orbit-cli
#   scripts/mail-e2e.sh                 # BIN=target/release by default
#   MEASURE=1 scripts/mail-e2e.sh       # also backfill 1000 synthetic messages and report RAM/disk
#
# Uses a throwaway ORBIT_HOME and ports 17443 (agent) / 17480 (orbit-mail). Everything is
# removed on exit (the launchd job / systemd unit, the container, the temp dir).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$(cd "${BIN:-$ROOT/target/release}" && pwd)"
WORK="$(mktemp -d)"
export ORBIT_HOME="$WORK/home"
AGENT_PORT=17443
MAIL_LISTEN=127.0.0.1:17480
GM=orbit-mail-e2e-$$
ORBIT="$BIN/orbit"

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

cleanup() {
  set +e
  [ -n "${EVENTS_PID:-}" ] && kill "$EVENTS_PID" 2>/dev/null
  [ -n "${AGENT_PID:-}" ] && kill "$AGENT_PID" 2>/dev/null
  if [ "$(uname)" = Darwin ]; then
    launchctl bootout "gui/$(id -u)/dev.orbit.mail" 2>/dev/null
    rm -f "$HOME/Library/LaunchAgents/dev.orbit.mail.plist"
  else
    systemctl --user disable --now orbit-mail.service 2>/dev/null
    rm -f "$HOME/.config/systemd/user/orbit-mail.service"
    systemctl --user daemon-reload 2>/dev/null
  fi
  docker rm -f "$GM" >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

if [ "$(uname)" = Darwin ] && [ -f "$HOME/Library/LaunchAgents/dev.orbit.mail.plist" ]; then
  echo "refusing to run: $HOME/Library/LaunchAgents/dev.orbit.mail.plist exists (a real orbit-mail install)"; exit 1
fi

wait_until() { # timeout_secs description command...
  t=$1; shift; what=$1; shift
  i=0
  until "$@" >/dev/null 2>&1; do
    i=$((i + 1)); [ $i -gt $((t * 4)) ] && { echo "timed out: $what"; return 1; }
    sleep 0.25
  done
}

send_mail() { # from subject body [to]
  python3 -I - "$SMTP" "$1" "$2" "$3" "${4:-alice@example.com}" <<'PY'
import smtplib, sys, email.utils
from email.message import EmailMessage
port, frm, subj, body, to = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]
m = EmailMessage()
m["From"], m["To"], m["Subject"] = frm, to, subj
m["Date"] = email.utils.formatdate(localtime=True)
m["Message-ID"] = email.utils.make_msgid(domain="e2e.example")
m.set_content(body)
with smtplib.SMTP("127.0.0.1", port, local_hostname="e2e") as s:
    s.send_message(m)
PY
}

step "GreenMail"
docker run -d --rm --name "$GM" -p 127.0.0.1::3025 -p 127.0.0.1::3143 \
  -e GREENMAIL_OPTS='-Dgreenmail.setup.test.smtp -Dgreenmail.setup.test.imap -Dgreenmail.hostname=0.0.0.0 -Dgreenmail.users=alice:secret@example.com,bob:secret@example.com -Dgreenmail.users.login=email' \
  greenmail/standalone:latest >/dev/null
IMAP=$(docker port "$GM" 3143/tcp | head -1 | sed 's/.*://')
SMTP=$(docker port "$GM" 3025/tcp | head -1 | sed 's/.*://')
wait_until 60 "GreenMail IMAP" python3 -I -c "import socket; s=socket.create_connection(('127.0.0.1',$IMAP),2); assert s.recv(100).startswith(b'* OK')"
wait_until 60 "GreenMail SMTP" python3 -I -c "import smtplib; smtplib.SMTP('127.0.0.1',$SMTP,timeout=3).noop()"
echo "IMAP 127.0.0.1:$IMAP, SMTP 127.0.0.1:$SMTP"

step "Mail history"
send_mail "Hausverwaltung Müller <landlord@hv-mueller.example>" "Heizungswartung am Montag" "Sehr geehrte Mieter, die jährliche Heizungswartung findet am Montag ab 9 Uhr statt."
send_mail "Shop <orders@shop.example>" "Your order has shipped" "Parcel ZX81 is on its way."
send_mail "Alice's Bank <noreply@bank.example>" "Kontoauszug Oktober" "Ihr Kontoauszug steht bereit."

step "Local agent (anchor)"
"$ORBIT" init --name e2e --anchor --transport static --listen "127.0.0.1:$AGENT_PORT" --advertise "127.0.0.1:$AGENT_PORT" >/dev/null
ORBIT_LOG=info "$BIN/orbit-agent" >"$WORK/agent.log" 2>&1 &
AGENT_PID=$!
wait_until 30 "agent" "$ORBIT" nodes
"$ORBIT" nodes

step "orbit mail setup (installs and starts orbit-mail on this node)"
"$ORBIT" mail setup --bin "$BIN/orbit-mail" --listen "$MAIL_LISTEN"
wait_until 30 "orbit-mail health" curl -sf "http://$MAIL_LISTEN/v1/health"
wait_until 30 "mail intents" sh -c "'$ORBIT' intents | grep -q mail.search"

step "orbit mail account add (generic IMAP, password via --password-stdin)"
printf 'secret\n' | "$ORBIT" mail account add alice@example.com --imap "127.0.0.1:$IMAP" --no-tls --password --password-stdin
wait_until 60 "initial sync" sh -c "'$ORBIT' --json mail accounts | grep -q '\"state\": \"idle\"'"
"$ORBIT" mail accounts

step "orbit mail search"
"$ORBIT" mail search 'from:landlord heizung'
"$ORBIT" mail search 'Heizungswartungen'   # stemmed variant
ID=$("$ORBIT" --json mail search 'heizung' | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["hits"][0]["id"])')

step "orbit call mail.get"
"$ORBIT" call mail.get "{\"id\":\"$ID\",\"max_chars\":300}"

step "orbit events 'mail.*' while a new mail arrives"
"$ORBIT" events 'mail.*' >"$WORK/events.txt" 2>&1 &
EVENTS_PID=$!
sleep 2
SENT=$(date +%s)
send_mail "Landlord <landlord@hv-mueller.example>" "Wasser wird abgestellt" "Am Dienstag wird von 10 bis 12 Uhr das Wasser abgestellt."
wait_until 20 "mail.received" grep -q mail.received "$WORK/events.txt"
echo "mail.received after ~$(( $(date +%s) - SENT ))s:"
cat "$WORK/events.txt"
kill "$EVENTS_PID"; EVENTS_PID=

step "service + glance"
"$ORBIT" services
"$ORBIT" rpc glances.list | python3 -I -c 'import json,sys; [print(g["title"], "-", g["summary"]) for g in json.load(sys.stdin)]'

if [ "${MEASURE:-0}" = 1 ]; then
  step "Measurement: backfill 1000 synthetic messages (account bob)"
  python3 -I - "$SMTP" <<'PY'
import smtplib, sys, random, email.utils
from email.message import EmailMessage
random.seed(7)
words = ("the of and to in is for on with that this from by at are be as your we an or will not have you our can more "
         "invoice payment order account meeting project report update please thanks regards team monday tuesday office "
         "rechnung zahlung termin bitte danke grüße wohnung vertrag kündigung frist bericht projekt besprechung "
         "delivery shipping parcel tracking password security notice newsletter offer discount event calendar travel "
         "flight hotel booking confirmation receipt tax return document attached review draft deadline schedule").split()
s = smtplib.SMTP("127.0.0.1", int(sys.argv[1]), local_hostname="e2e")
total = 0
for i in range(1000):
    n = random.choice([150, 300, 600, 1200, 2500])
    text = " ".join(random.choice(words) for _ in range(n))
    m = EmailMessage()
    m["From"] = f"Sender {i % 40} <sender{i % 40}@example.org>"
    m["To"] = "bob@example.com"
    m["Subject"] = " ".join(random.choice(words) for _ in range(6)).capitalize()
    m["Date"] = email.utils.formatdate(localtime=True)
    m["Message-ID"] = email.utils.make_msgid(domain="bulk.example")
    m.set_content(text)
    if i % 2 == 0:
        m.add_alternative("<html><body><p>" + text.replace(". ", "</p><p>") + "</p></body></html>", subtype="html")
    raw = m.as_bytes()
    total += len(raw)
    s.sendmail(m["From"], ["bob@example.com"], raw)
s.quit()
print(f"seeded 1000 messages, {total/1000/1024:.1f} KB average, {total/1024/1024:.1f} MB total")
PY
  MAILPID=$(pgrep -f "$BIN/orbit-mail serve" | head -1)
  BEFORE=$(du -sk "$ORBIT_HOME/mail/index" | cut -f1)
  printf 'secret\n' | "$ORBIT" mail account add bob@example.com --imap "127.0.0.1:$IMAP" --no-tls --password --password-stdin >/dev/null
  START=$(date +%s); PEAK=0
  while :; do
    RSS=$(ps -o rss= -p "$MAILPID" | tr -d ' '); [ "$RSS" -gt "$PEAK" ] && PEAK=$RSS
    "$ORBIT" --json mail accounts | python3 -I -c 'import json,sys; a=[x for x in json.load(sys.stdin)["accounts"] if x["id"]=="bob-example"]; sys.exit(0 if a and a[0]["state"]=="idle" and a[0]["counts"]["messages"]>=1000 else 1)' && break
    [ $(( $(date +%s) - START )) -gt 600 ] && { echo "backfill timed out"; break; }
    sleep 0.5
  done
  ELAPSED=$(( $(date +%s) - START ))
  sleep 4  # let the commit timer settle
  AFTER=$(du -sk "$ORBIT_HOME/mail/index" | cut -f1)
  IDLE_RSS=$(ps -o rss= -p "$MAILPID" | tr -d ' ')
  echo "backfill of 1000 messages: ${ELAPSED}s, peak RSS $((PEAK / 1024)) MB, RSS after $((IDLE_RSS / 1024)) MB"
  echo "index growth: $(( (AFTER - BEFORE) / 1024 )) MB per 1000 messages ($((AFTER - BEFORE)) KB)"
  du -sh "$ORBIT_HOME/mail/blobs" "$ORBIT_HOME/mail/index" "$ORBIT_HOME/mail/state.db"* 2>/dev/null
  "$BIN/orbit-mail" --home "$ORBIT_HOME" stats
  "$ORBIT" mail search 'rechnung zahlung' --limit 3
fi

step "OK"
