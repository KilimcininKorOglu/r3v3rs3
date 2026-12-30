#!/usr/bin/env bash
# Installs or upgrades r3v3rs3 from a GitHub release and runs it as a systemd service.
#
#   curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash
#   curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash -s -- --webui 0.0.0.0:46492
#   curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash -s -- --password s3cret-PASSWORD
#   curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash -s -- --agent --master master.example.com:9443 --token TOKEN
set -euo pipefail

REPO="KilimcininKorOglu/r3v3rs3"
# The services replace their own binary at an upgrade, so its directory is writable for them.
# It holds nothing else: /usr/local/bin has only links to it and stays read-only for them.
INSTALL_DIR="/opt/r3v3rs3/bin"
BIN="$INSTALL_DIR/r3-server"
SERVER_LINK="/usr/local/bin/r3-server"
AGENT_BIN="/usr/local/bin/r3-agent"
CLI_BIN="/usr/local/bin/r3"
CONFIG_DIR="/etc/r3v3rs3"
LOG_DIR="/var/log/r3v3rs3"
UNIT="/etc/systemd/system/r3-server.service"
DEFAULT_WEBUI="127.0.0.1:46492"
AGENT_UNIT="/etc/systemd/system/r3-agent.service"
AGENT_DATA_DIR="/var/lib/r3v3rs3-agent"
# The token is readable only by root and lives only until the enrollment.
AGENT_TOKEN_FILE="$AGENT_DATA_DIR/token.env"
# The files of an enrolled agent. The target file marks a complete identity.
AGENT_IDENTITY_FILES="agent.key agent.pem ca.pem target"

version=""
webui=""
password=""
agent=false
master=""
token=""

usage() {
	cat <<EOF
Usage: install.sh [--version X.Y.Z] [--webui ADDR] [--password PASSWORD]
       install.sh --agent [--version X.Y.Z] [--master HOST:PORT] [--token TOKEN]

  --version X.Y.Z    Install this release. The default is the latest release.
  --webui ADDR       The admin WebUI address, for example 127.0.0.1:46492 or 0.0.0.0:46492.
                     Without this option the script asks for it. The default is the address of
                     the installed service, or $DEFAULT_WEBUI.
  --password PASS    The password of the admin account that the install creates. Without this
                     option the script generates a strong random password and prints it.
  --agent            Install the agent of a deployment platform target instead of the server.
  --master HOST:PORT The agent port of the master. An upgrade keeps the installed address.
  --token TOKEN      The enrollment token of the target from the Targets page. A new token
                     enrolls the agent again. An upgrade of an enrolled agent needs no token.
EOF
}

die() {
	echo "error: $*" >&2
	exit 1
}

info() {
	echo "==> $*"
}

warn() {
	echo "warning: $*" >&2
}

# Reads from the terminal, so the prompts also work when the script comes through a pipe.
has_tty() {
	[ -c /dev/tty ] && { : </dev/tty; } 2>/dev/null
}

ask() {
	local prompt=$1 default=$2 answer=""
	if has_tty; then
		read -r -p "$prompt [$default]: " answer </dev/tty
	fi
	printf '%s' "${answer:-$default}"
}

parse_args() {
	while [ $# -gt 0 ]; do
		case "$1" in
		--version)
			[ $# -ge 2 ] || die "--version needs a value"
			version="${2#v}"
			shift 2
			;;
		--webui)
			[ $# -ge 2 ] || die "--webui needs a value"
			webui="$2"
			shift 2
			;;
		--password)
			[ $# -ge 2 ] || die "--password needs a value"
			password="$2"
			shift 2
			;;
		--agent)
			agent=true
			shift
			;;
		--master)
			[ $# -ge 2 ] || die "--master needs a value"
			master="$2"
			shift 2
			;;
		--token)
			[ $# -ge 2 ] || die "--token needs a value"
			token="$2"
			shift 2
			;;
		-h | --help)
			usage
			exit 0
			;;
		*) die "unknown option: $1" ;;
		esac
	done
	if [ "$agent" = true ]; then
		[ -z "$webui" ] || die "--webui is an option of the server, not of the agent"
		[ -z "$password" ] || die "--password is an option of the server, not of the agent"
	else
		[ -z "$master$token" ] || die "--master and --token need --agent"
	fi
}

check_system() {
	[ "$(id -u)" -eq 0 ] || die "run the script as root"
	[ "$(uname -s)" = "Linux" ] || die "r3v3rs3 supports only Linux"
	[ -d /run/systemd/system ] || die "systemd is not running on this system"
	local tool
	for tool in curl tar xz sha256sum find systemctl; do
		command -v "$tool" >/dev/null || die "$tool is required"
	done
}

detect_target() {
	local arch
	case "$(uname -m)" in
	x86_64 | amd64) arch=x86_64 ;;
	aarch64 | arm64) arch=aarch64 ;;
	*) die "no release binary exists for $(uname -m); use x86_64 or aarch64" ;;
	esac
	# The release targets glibc 2.17, so it runs on every glibc distribution, for example
	# Rocky 8 or Debian 10. A musl distribution such as Alpine has no glibc loader, so the
	# binary cannot run there; build r3v3rs3 from source with cargo instead.
	if ls /lib/ld-musl-*.so.1 >/dev/null 2>&1; then
		die "this system uses musl libc; build r3v3rs3 from source with cargo instead"
	fi
	echo "$arch-unknown-linux-gnu"
}

fetch_release_json() {
	local api="https://api.github.com/repos/$REPO/releases/latest"
	if [ -n "$version" ]; then
		api="https://api.github.com/repos/$REPO/releases/tags/v$version"
	fi
	curl -fsSL -H "Accept: application/vnd.github+json" "$api" || die "cannot read the release from $api"
}

# Prints the sha256 digest that GitHub stores for the named release asset.
asset_digest() {
	local json=$1 file=$2
	printf '%s' "$json" |
		grep -oE '"(name|digest)": *"[^"]*"' |
		awk -F'"' -v f="$file" '$2 == "name" { hit = ($4 == f); next } $2 == "digest" && hit { sub(/^sha256:/, "", $4); print $4; exit }'
}

# Extracts the first of the named members that the archive holds into the directory and prints its
# name. tar looks for the member itself: with pipefail, a listing piped into `grep -q` fails as soon
# as grep ends before tar wrote the name of the next member.
unpack_first() {
	local archive=$1 dir=$2 member
	shift 2
	for member in "$@"; do
		if tar -tf "$archive" "$member" >/dev/null 2>&1; then
			tar -xf "$archive" -C "$dir" "$member" && echo "$member"
			return
		fi
	done
	return 1
}

install_binary() {
	local target=$1 json tag file digest tmp member
	json=$(fetch_release_json)
	tag=$(printf '%s' "$json" | grep -oE '"tag_name": *"[^"]*"' | awk -F'"' '{ print $4; exit }')
	[ -n "$tag" ] || die "the release information has no tag"
	file="r3-server-$target.tar.xz"
	digest=$(asset_digest "$json" "$file")
	if [ -z "$digest" ]; then
		file="r3v3rs3-$target.tar.xz"
		digest=$(asset_digest "$json" "$file")
	fi
	[ -n "$digest" ] || die "release $tag has no sha256 digest for $file"

	tmp=$(mktemp -d)
	# shellcheck disable=SC2064 # expand the path now, the variable is local
	trap "rm -rf '$tmp'" EXIT
	info "Downloading r3-server $tag for $target"
	curl -fsSL -o "$tmp/$file" "https://github.com/$REPO/releases/download/$tag/$file"
	echo "$digest  $tmp/$file" | sha256sum -c --quiet - || die "the sha256 digest of $file does not match"
	# Both modes are explicit: the service user must enter the directories under any umask.
	install -d -m 0755 "$(dirname "$INSTALL_DIR")" "$INSTALL_DIR"
	member=$(unpack_first "$tmp/$file" "$tmp" r3-server r3v3rs3) || die "$file holds no server binary"
	install -m 0755 "$tmp/$member" "$BIN.new"

	# Replace the file with a rename, because the running service holds the old binary open.
	mv -f "$BIN.new" "$BIN"
	# A directory under /opt does not get the label of a program by itself on an SELinux host.
	if command -v restorecon >/dev/null 2>&1; then
		restorecon -R "$(dirname "$INSTALL_DIR")"
	fi
	# Each name is a link to the binary. A link also replaces the binary that an earlier
	# release of this script installed under the same name.
	local link
	for link in "$SERVER_LINK" "$AGENT_BIN" "/usr/local/bin/r3v3rs3"; do
		ln -sfn "$BIN" "$link"
	done
	"$BIN" --help >/dev/null || die "$BIN does not start on this system; the release needs a newer glibc"
	installed_tag=$tag

	if [ "$agent" = false ]; then
		local cli_file="r3-$target.tar.gz"
		local cli_digest
		cli_digest=$(asset_digest "$json" "$cli_file")
		if [ -z "$cli_digest" ]; then
			cli_file="r3v3rs3-cli-$target.tar.gz"
			cli_digest=$(asset_digest "$json" "$cli_file")
		fi
		if [ -n "$cli_digest" ]; then
			info "Downloading r3 $tag for $target"
			if curl -fsSL -o "$tmp/$cli_file" "https://github.com/$REPO/releases/download/$tag/$cli_file" 2>/dev/null; then
				if echo "$cli_digest  $tmp/$cli_file" | sha256sum -c --quiet - 2>/dev/null; then
					if member=$(unpack_first "$tmp/$cli_file" "$tmp" r3 r3v3rs3-cli); then
						install -m 0755 "$tmp/$member" "$CLI_BIN"
					fi
					ln -sf "$CLI_BIN" "/usr/local/bin/r3v3rs3-cli"
				fi
			fi
		fi
	fi
}

choose_webui() {
	local current=""
	if [ -f "$UNIT" ]; then
		current=$(awk -F= '$1 == "Environment" && $2 == "R3V3RS3_WEBUI" { print $3 }' "$UNIT")
	fi
	if [ -z "$webui" ]; then
		webui=$(ask "Admin WebUI address" "${current:-$DEFAULT_WEBUI}")
	fi
	[[ "$webui" =~ ^([0-9.]+|\[[0-9a-fA-F:.]+\]):([0-9]+)$ ]] || die "the WebUI address must be IP:PORT, for example $DEFAULT_WEBUI"
	local port=${BASH_REMATCH[2]}
	[ "$port" -ge 1 ] && [ "$port" -le 65535 ] || die "the WebUI port must be between 1 and 65535"
}

# Generates a strong random password. base64 of 48 random bytes, stripped of the
# punctuation that a terminal or a password manager may mangle, cut to 24 characters.
generate_password() {
	local raw
	raw=$(head -c 48 /dev/urandom | base64 | tr -d '/+=')
	printf '%s' "${raw:0:24}"
}

# Creates the admin account as the last step of an install. An upgrade keeps the
# existing accounts and creates no account.
create_admin() {
	if [ -s "$CONFIG_DIR/r3v3rs3.db" ] || [ -f "$CONFIG_DIR/accounts.toml" ] || [ -f "$CONFIG_DIR/accounts.toml.migrated" ]; then
		return
	fi
	if [ -z "$password" ]; then
		password=$(generate_password)
	fi
	if ! printf '%s\n' "$password" | R3V3RS3_PASSWORD="$password" "$BIN" add-user --config-dir "$CONFIG_DIR" admin; then
		die "cannot create the admin account"
	fi
	account_created=true
}

# Creates the user of the server and of the agent. The docker group gives it the Docker socket.
create_service_user() {
	if ! getent group docker >/dev/null 2>&1; then
		groupadd -r docker 2>/dev/null || addgroup -S docker 2>/dev/null || true
	fi
	if ! id -u r3v3rs3 >/dev/null 2>&1; then
		useradd --system --no-create-home --user-group --shell /usr/sbin/nologin r3v3rs3 2>/dev/null || \
		useradd --system --no-create-home --user-group --shell /bin/false r3v3rs3 2>/dev/null || \
		adduser -S -D -H -s /sbin/nologin r3v3rs3 2>/dev/null || true
	fi
	if getent group docker >/dev/null 2>&1; then
		usermod -aG docker r3v3rs3 2>/dev/null || addgroup r3v3rs3 docker 2>/dev/null || true
	fi
	id -u r3v3rs3 >/dev/null 2>&1 || die "cannot create the r3v3rs3 user"
	getent group docker >/dev/null 2>&1 || die "cannot create the docker group"
}

# Gives the directory to the user of the services, also after an install that ran as root. The
# files of the Compose apps keep their owners, because running containers write there as their
# own users. A file that already has the right owner is skipped, because the running service can
# delete its temporary files at any moment.
own_dir() {
	find "$1" -ignore_readdir_race -path "$1/compose/*" -prune -o ! -user r3v3rs3 -exec chown -h r3v3rs3:r3v3rs3 {} +
}

# Writes the service file. An unchanged file stays untouched, because systemd reports a newer file as
# a change, and start_server restarts a changed service.
write_unit() {
	cat >"$UNIT.new" <<EOF
[Unit]
Description=r3-server reverse proxy
Documentation=https://r3v3rs3.keremgok.tr/
Wants=network-online.target
After=network-online.target

[Service]
Type=notify
NotifyAccess=main
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
# The container logs of Docker belong to root: reading their size and emptying them needs the
# DAC capabilities. The docker group gives the same reach through the engine already.
# CAP_NET_ADMIN lets the server keep its nftables table when [firewall] enabled is set.
AmbientCapabilities=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_NET_BIND_SERVICE CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectControlGroups=true
# The panel upgrade writes the new binary next to the running one and renames it over the
# old one, so the directory of the binary must stay writable under ProtectSystem=strict.
# That directory holds only this binary.
ReadWritePaths=$CONFIG_DIR $LOG_DIR $INSTALL_DIR -$(docker_logs_dir)
Environment=R3V3RS3_CONFIG_DIR=$CONFIG_DIR
Environment=R3V3RS3_LOG_DIR=$LOG_DIR
Environment=R3V3RS3_WEBUI=$webui
# glibc gives each busy thread its own malloc arena and keeps the freed pages of every arena;
# two arenas bound that retained memory on a long-running server.
Environment=MALLOC_ARENA_MAX=2
ExecStart=$BIN start
# SIGUSR2 hands the listeners to a new process without dropping the connections. With
# worker_mode = "workers" the server finishes its requests and restarts itself instead.
ExecReload=/bin/kill -USR2 \$MAINPID
# The server shuts down gracefully on SIGINT.
KillSignal=SIGINT
Restart=on-failure
RestartSec=5
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
EOF
	if [ -f "$UNIT" ] && [ "$(<"$UNIT.new")" = "$(<"$UNIT")" ]; then
		rm -f "$UNIT.new"
	else
		sync "$UNIT.new"
		mv -f "$UNIT.new" "$UNIT"
	fi
}

# Waits until the main process of the service runs the installed binary. The reload returns before
# the handover ends, and the old process keeps answering until then, so an active service proves
# nothing. The process id proves nothing either: in the workers mode the server keeps it. The server
# gives a new process 60 seconds to get ready, so the limit here is longer.
wait_for_handover() {
	local attempt pid
	for attempt in $(seq 1 90); do
		pid=$(systemctl show -p MainPID r3-server)
		if [ "/proc/${pid#MainPID=}/exe" -ef "$BIN" ] && systemctl is-active --quiet r3-server; then
			return 0
		fi
		sleep 1
	done
	return 1
}

# Starts the installed binary. A running server hands its ports to the new process, so its sites stay
# up. The new process inherits the environment and the limits of the old one, so a changed service
# file or drop-in needs a restart, which closes the ports until the open connections end.
start_server() {
	local stale
	stale=$(systemctl show -p NeedDaemonReload r3-server)
	systemctl daemon-reload
	systemctl enable r3-server >/dev/null 2>&1
	if [ "$stale" = "NeedDaemonReload=no" ] && systemctl is-active --quiet r3-server; then
		info "Handing the ports over to the new process"
		if systemctl reload r3-server && wait_for_handover; then
			return
		fi
		warn "the new process did not take the ports over; restarting the service"
	fi
	systemctl restart r3-server
}

# True when a drop-in of the service sets R3V3RS3_WEBUI_LISTEN=false, so the WebUI has no
# TCP listener and only a proxy of the server serves it.
webui_listener_off() {
	systemctl show -p Environment r3-server 2>/dev/null | grep -Eq '(^|[= ])R3V3RS3_WEBUI_LISTEN=(false|0|no|off)( |$)'
}

wait_for_webui() {
	local host=${webui%:*} port=${webui##*:} attempt
	case "$host" in
	0.0.0.0) host="127.0.0.1" ;;
	"[::]") host="[::1]" ;;
	esac
	for attempt in $(seq 1 30); do
		if webui_listener_off; then
			# The service is Type=notify, so it is active once its ports listen.
			if systemctl is-active --quiet r3-server; then
				return
			fi
		# Connection errors are expected until the service listens.
		elif curl -fs -o /dev/null "http://$host:$port/"; then
			return
		fi
		sleep 1
	done
	systemctl --no-pager status r3-server || true
	journalctl --no-pager -u r3-server -n 50 || true
	die "the server did not start within $attempt seconds"
}

# Inserts one accept rule for the WebUI port into the INPUT chain of one iptables
# backend, and keeps the rule over a reboot. A no-op when the tool is missing, when a
# rule already accepts the port, and when no catch-all REJECT or DROP blocks it.
open_iptables() {
	local cmd=$1 conf=$2 port=$3 rules
	command -v "$cmd" >/dev/null 2>&1 || return 0
	rules=$("$cmd" -S INPUT 2>/dev/null) || return 0
	if printf '%s\n' "$rules" | grep -- "--dport $port " >/dev/null; then
		return 0
	fi
	# A policy other than ACCEPT, or a REJECT or DROP rule, needs an explicit accept.
	if printf '%s\n' "$rules" | grep -E -- '^(-P INPUT (DROP|REJECT)|-A INPUT .*(-j|--jump) (REJECT|DROP))' >/dev/null; then
		if "$cmd" -I INPUT -p tcp -m state --state NEW -m tcp --dport "$port" -j ACCEPT; then
			info "Opened port $port/tcp in $cmd"
		else
			warn "$cmd did not open port $port; open it by hand"
			return 0
		fi
	fi
	if command -v netfilter-persistent >/dev/null 2>&1; then
		netfilter-persistent save >/dev/null 2>&1
	elif [ -d "$conf" ]; then
		local rules_file="rules.v4"
		if [ "$cmd" = "ip6tables" ]; then
			rules_file="rules.v6"
		fi
		"$cmd"-save >"$conf/$rules_file"
	else
		warn "the $cmd rule does not survive a reboot; no persistence tool found"
	fi
}

# Opens the WebUI port in the local firewall. Cloud images such as the Oracle Ubuntu
# one ship a firewall that rejects every port no rule accepts, so a WebUI bound beyond
# the loopback interface stays unreachable without this step.
open_firewall() {
	local host=${webui%:*} port=${webui##*:}
	case "$host" in
	127.* | ::1 | "[::1]") return 0 ;;
	esac
	if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
		if firewall-cmd --add-port="$port/tcp" >/dev/null && firewall-cmd --runtime-to-permanent >/dev/null; then
			info "Opened port $port/tcp in firewalld"
		else
			warn "firewalld did not open port $port; open it by hand"
		fi
	elif command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep "Status: active" >/dev/null; then
		if ufw allow "$port/tcp" >/dev/null; then
			info "Opened port $port/tcp in ufw"
		else
			warn "ufw did not open port $port; open it by hand"
		fi
	else
		open_iptables iptables /etc/iptables "$port"
		case "$host" in
		"["*) open_iptables ip6tables /etc/iptables "$port" ;;
		esac
	fi
}

# The directory of the container log files of Docker Engine. The platform reads their size and
# empties them; a host without a running engine gets the default path of Docker.
docker_logs_dir() {
	root=$(docker info --format '{{.DockerRootDir}}' 2>/dev/null) || root=""
	echo "${root:-/var/lib/docker}/containers"
}

check_docker() {
	[ -S /var/run/docker.sock ] || die "the agent runs the apps with Docker Engine, and /var/run/docker.sock does not exist"
	if ! docker compose version >/dev/null 2>&1; then
		echo "warning: the docker compose plugin is missing, so Compose apps cannot run on this target" >&2
	fi
}

install_docker() {
	if command -v docker >/dev/null 2>&1; then
		return
	fi
	info "Installing Docker"
	local installed=false
	if command -v apt-get >/dev/null 2>&1; then
		if apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq docker.io docker-compose-plugin >/dev/null 2>&1; then
			installed=true
		fi
	elif command -v dnf >/dev/null 2>&1; then
		if dnf install -y -q moby-engine docker-compose-plugin >/dev/null 2>&1; then
			installed=true
		fi
	elif command -v apk >/dev/null 2>&1; then
		if apk add --no-cache docker docker-cli-compose >/dev/null 2>&1; then
			installed=true
		fi
	fi
	if [ "$installed" = false ]; then
		local d_script
		d_script=$(mktemp)
		if curl -fsSL https://get.docker.com -o "$d_script" && [ -s "$d_script" ]; then
			sh "$d_script" || warn "Docker setup script failed; install Docker by hand"
		else
			warn "failed to download Docker installation script; install Docker by hand"
		fi
		rm -f "$d_script"
	fi
}

# Installs the packages that the server and its deployment platform need: git builds a Git
# app, Docker runs the apps, the compose plugin starts Compose apps, and nano edits the
# config files. Already-installed packages stay untouched.
install_packages() {
	local pkgs=()
	local pkg
	for pkg in git nano; do
		command -v "$pkg" >/dev/null 2>&1 || pkgs+=("$pkg")
	done
	install_docker
	if command -v docker >/dev/null 2>&1 && ! docker compose version >/dev/null 2>&1; then
		if command -v apt-get >/dev/null 2>&1; then
			pkgs+=(docker-compose-plugin)
		elif command -v dnf >/dev/null 2>&1; then
			pkgs+=(docker-compose-plugin)
		fi
	fi
	if [ "${#pkgs[@]}" -gt 0 ]; then
		info "Installing packages: ${pkgs[*]}"
		if command -v apt-get >/dev/null 2>&1; then
			apt-get update >/dev/null
			DEBIAN_FRONTEND=noninteractive apt-get install -y "${pkgs[@]}" || warn "apt-get could not install: ${pkgs[*]}"
		elif command -v dnf >/dev/null 2>&1; then
			dnf install -y "${pkgs[@]}" || warn "dnf could not install: ${pkgs[*]}"
		elif command -v yum >/dev/null 2>&1; then
			yum install -y "${pkgs[@]}" || warn "yum could not install: ${pkgs[*]}"
		else
			warn "no known package manager; install ${pkgs[*]} by hand"
		fi
	fi
}

choose_master() {
	local current=""
	if [ -f "$AGENT_UNIT" ]; then
		current=$(awk -F= '$1 == "Environment" && $2 == "R3V3RS3_AGENT_MASTER" { print $3 }' "$AGENT_UNIT")
	fi
	if [ -z "$master" ]; then
		master=$(ask "Agent port of the master (HOST:PORT)" "$current")
	fi
	[[ "$master" =~ ^([A-Za-z0-9.-]+|\[[0-9a-fA-F:.]+\]):([0-9]+)$ ]] || die "the master address must be HOST:PORT, for example master.example.com:9443"
	local port=${BASH_REMATCH[2]}
	[ "$port" -ge 1 ] && [ "$port" -le 65535 ] || die "the agent port must be between 1 and 65535"
}

is_enrolled() {
	[ -f "$AGENT_DATA_DIR/target" ]
}

# An enrolled agent needs no token. A token enrolls the agent again.
choose_token() {
	if [ -z "$token" ] && ! is_enrolled && has_tty; then
		read -r -s -p "Enrollment token: " token </dev/tty
		echo >/dev/tty
	fi
	if [ -z "$token" ]; then
		is_enrolled || die "the agent is not enrolled; pass the token of its target with --token"
		return
	fi
	[[ "$token" =~ ^[A-Za-z0-9]{43}\.[0-9a-f]{64}$ ]] || die "the token must be the enrollment token of the Targets page"
}

# Moves the identity of an earlier enrollment aside, so that the agent enrolls with the new token.
set_aside_identity() {
	local file
	for file in $AGENT_IDENTITY_FILES; do
		if [ -f "$AGENT_DATA_DIR/$file" ]; then
			mv -f "$AGENT_DATA_DIR/$file" "$AGENT_DATA_DIR/$file.old"
		fi
	done
}

restore_identity() {
	local file
	for file in $AGENT_IDENTITY_FILES; do
		if [ -f "$AGENT_DATA_DIR/$file.old" ]; then
			mv -f "$AGENT_DATA_DIR/$file.old" "$AGENT_DATA_DIR/$file"
		fi
	done
}

drop_old_identity() {
	local file
	for file in $AGENT_IDENTITY_FILES; do
		rm -f "$AGENT_DATA_DIR/$file.old"
	done
}

write_token_file() {
	(
		umask 077
		printf 'R3V3RS3_AGENT_TOKEN=%s\n' "$token" >"$AGENT_TOKEN_FILE"
	)
}

write_agent_unit() {
	cat >"$AGENT_UNIT" <<EOF
[Unit]
Description=r3-agent of a deployment platform target
Documentation=https://r3v3rs3.keremgok.tr/reference/platform/
Wants=network-online.target
After=network-online.target docker.service

[Service]
Type=simple
User=r3v3rs3
Group=r3v3rs3
SupplementaryGroups=docker
# The DAC capabilities read and empty the container logs of Docker, which belong to root, write
# the new binary at an upgrade and delete the files that the containers of a Compose app wrote.
# CAP_NET_ADMIN lets the agent keep its nftables table when the master enables the firewall.
AmbientCapabilities=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
CapabilityBoundingSet=CAP_DAC_READ_SEARCH CAP_DAC_OVERRIDE CAP_NET_ADMIN
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
# The automatic upgrade of the agent writes the new binary next to the running one and
# renames it over the old one, so the directory of the binary must stay writable. That
# directory holds only this binary.
ReadWritePaths=$AGENT_DATA_DIR $INSTALL_DIR -$(docker_logs_dir)
Environment=R3V3RS3_AGENT_MASTER=$master
Environment=R3V3RS3_AGENT_DATA_DIR=$AGENT_DATA_DIR
# Holds the enrollment token until the agent is enrolled.
EnvironmentFile=-$AGENT_TOKEN_FILE
ExecStart=$BIN agent
# The agent closes its connection gracefully on SIGINT.
KillSignal=SIGINT
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
}

agent_failed() {
	systemctl --no-pager status r3-agent || systemctl --no-pager status r3v3rs3-agent || true
	journalctl --no-pager -u r3-agent -u r3v3rs3-agent -n 50 || true
	die "$*"
}

# Waits until the agent stores the identity of its target.
wait_for_enrollment() {
	local attempt
	for attempt in $(seq 1 30); do
		if is_enrolled; then
			return 0
		fi
		sleep 1
	done
	return 1
}

start_agent() {
	systemctl daemon-reload
	systemctl enable r3-agent >/dev/null 2>&1
	systemctl restart r3-agent
	if [ -z "$token" ]; then
		sleep 2
		systemctl is-active --quiet r3-agent || agent_failed "the agent service did not start"
		return
	fi
	if ! wait_for_enrollment; then
		systemctl stop r3-agent >/dev/null 2>&1 || true
		rm -f "$AGENT_TOKEN_FILE"
		restore_identity
		# An agent of an earlier enrollment keeps running with its old identity.
		if is_enrolled; then
			systemctl start r3-agent
		fi
		agent_failed "the agent did not enroll at $master within 30 seconds"
	fi
	# A token works only once, so it has no use after the enrollment.
	rm -f "$AGENT_TOKEN_FILE"
	drop_old_identity
}

main_agent() {
	check_docker
	local target
	target=$(detect_target)
	choose_master
	choose_token
	install_binary "$target"
	create_service_user

	install -d -m 0700 "$AGENT_DATA_DIR"
	if [ -n "$token" ]; then
		set_aside_identity
		write_token_file
	fi
	if systemctl is-active --quiet r3v3rs3-agent 2>/dev/null; then
		info "Stopping legacy r3v3rs3-agent.service"
		systemctl stop r3v3rs3-agent 2>/dev/null || true
	fi
	if [ -f /etc/systemd/system/r3v3rs3-agent.service ]; then
		systemctl disable r3v3rs3-agent 2>/dev/null || true
		rm -f /etc/systemd/system/r3v3rs3-agent.service
	fi

	own_dir "$AGENT_DATA_DIR"
	write_agent_unit
	start_agent

	cat <<EOF

The r3-agent $installed_tag is running and connected to $master.

  Binary:   $BIN
  Command:  $AGENT_BIN
  Data:     $AGENT_DATA_DIR
  Logs:     journalctl -u r3-agent
  Service:  systemctl status|restart|stop r3-agent

Run the script again with --agent to upgrade. The Targets page of the master shows the state of
the target.
EOF
}

main() {
	parse_args "$@"
	check_system
	if [ "$agent" = true ]; then
		main_agent
		return
	fi
	local target
	target=$(detect_target)
	choose_webui
	install_binary "$target"
	install_packages

	install -d -m 0700 "$CONFIG_DIR"
	install -d -m 0750 "$LOG_DIR"
	create_admin
	create_service_user
	own_dir "$CONFIG_DIR"
	own_dir "$LOG_DIR"

	if systemctl is-active --quiet r3v3rs3 2>/dev/null; then
		info "Stopping legacy r3v3rs3.service"
		systemctl stop r3v3rs3 2>/dev/null || true
	fi
	if [ -f /etc/systemd/system/r3v3rs3.service ]; then
		systemctl disable r3v3rs3 2>/dev/null || true
		rm -f /etc/systemd/system/r3v3rs3.service
	fi

	write_unit
	start_server
	open_firewall
	wait_for_webui
	create_admin
	local webui_line="http://$webui/"
	if webui_listener_off; then
		webui_line="no TCP listener (R3V3RS3_WEBUI_LISTEN=false); open it through its proxy"
	fi

	cat <<EOF

r3-server $installed_tag is running.

  WebUI:    $webui_line
  Binary:   $BIN
  Server:   $SERVER_LINK
  Agent:    $AGENT_BIN
  CLI:      $CLI_BIN
  Config:   $CONFIG_DIR
  Logs:     $LOG_DIR and journalctl -u r3-server
  Service:  systemctl status|restart|stop r3-server
  Add user: $SERVER_LINK add-user --config-dir $CONFIG_DIR <name>
EOF
	if [ "$account_created" = true ]; then
		cat <<EOF

  Admin:    admin
  Password: $password

  The script printed the password only here. Store it in a password manager now.
EOF
	fi
	cat <<EOF

Run the script again to upgrade.
EOF
}

installed_tag=""
account_created=false
main "$@"
