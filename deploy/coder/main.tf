terraform {
  required_providers {
    coder = {
      source  = "coder/coder"
      version = "2.20.0"
    }
    docker = {
      source  = "kreuzwerker/docker"
      version = "3.9.0"
    }
  }
}

provider "docker" {}

# No default on purpose: the path belongs to one host. Set it when publishing:
#   coder templates push livechat --directory deploy/coder --variable data_root=<path>
variable "data_root" {
  type        = string
  description = "Folder of the Docker host that holds the workspaces, on a large disk."
}

# Optional repository of global Claude rules, installed by its install.sh.
variable "config_repo" {
  type        = string
  description = "HTTPS address of a repository of global Claude rules, or empty."
  default     = ""
}

# Gives git access to private repositories. Coder asks for it once per user.
data "coder_external_auth" "github" {
  id = "github"
}

data "coder_workspace" "me" {}
data "coder_workspace_owner" "me" {}

locals {
  name = "coder-${lower(data.coder_workspace_owner.me.name)}-${lower(data.coder_workspace.me.name)}"
  # Build files are large: keep them out of Docker's own storage, which every
  # other container of the host shares.
  # Deleting a workspace leaves this folder in place.
  data_path = "${var.data_root}/${data.coder_workspace.me.id}"
}

resource "coder_agent" "main" {
  arch = "amd64"
  os   = "linux"
  dir  = "/home/coder"

  startup_script = <<-EOT
    #!/bin/sh
    set -eu
    # Git waits forever when the GitHub access is revoked, hence the timeouts.
    # A clone lands in its final folder only when it is complete.
    fetch() {
      rm -rf "$2.new"
      timeout -k 5 "$3" git clone --quiet "$1" "$2.new" && mv -T "$2.new" "$2"
    }

    # Global rules first: a failure there must not stop the project's clone.
    config="$HOME/.claude-config"
    if [ -d "$config" ]; then
      timeout -k 5 60 git -C "$config" pull --ff-only --quiet || echo "global rules: update failed, keeping the last version" >&2
    elif [ -n "${var.config_repo}" ]; then
      fetch "${var.config_repo}" "$config" 60 || echo "global rules: clone failed" >&2
    fi
    if [ -f "$config/install.sh" ]; then sh "$config/install.sh" || true; fi

    if [ ! -d "$HOME/LiveChat" ]; then
      fetch https://github.com/quentingimenez/LiveChat.git "$HOME/LiveChat" 900
    fi
  EOT
  # A session opened early would miss the rules and the project.
  startup_script_behavior = "blocking"

  env = {
    LISTEN_ADDRESS = "127.0.0.1"
  }

  metadata {
    display_name = "CPU"
    key          = "cpu"
    script       = "coder stat cpu"
    interval     = 10
    timeout      = 2
  }
  metadata {
    display_name = "RAM"
    key          = "mem"
    script       = "coder stat mem"
    interval     = 10
    timeout      = 2
  }
  metadata {
    display_name = "Disk"
    key          = "disk"
    script       = "coder stat disk --path /home/coder"
    interval     = 60
    timeout      = 2
  }
}

resource "docker_image" "workspace" {
  name = "coder-livechat:${substr(filesha256("${path.module}/Dockerfile"), 0, 12)}"
  build {
    context = path.module
  }
  # Workspaces share the image: deleting one must not remove it.
  keep_locally = true
}

resource "docker_network" "workspace" {
  name = local.name
}

resource "docker_container" "workspace" {
  count    = data.coder_workspace.me.start_count
  image    = docker_image.workspace.image_id
  name     = local.name
  hostname = data.coder_workspace.me.name
  init     = true

  # Time for the Coder agent to shut down. Other processes get no stop signal.
  destroy_grace_seconds = 30

  # Not privileged and no Docker socket: either would give root on the host.
  privileged    = false
  security_opts = ["no-new-privileges:true"]
  capabilities {
    drop = ["ALL"]
    # Only for PID 1: the entrypoint prepares the volumes then drops to the
    # coder user, and init needs KILL to forward the stop signal to it.
    add = ["CHOWN", "KILL", "SETUID", "SETGID"]
  }

  cpus        = "40"
  memory      = 32768
  memory_swap = 32768

  user       = "0:0"
  entrypoint = ["/bin/sh", "-c"]
  command = [<<-EOT
    set -e
    chmod 1777 /tmp
    chown coder:coder /home/coder
    exec setpriv --reuid=coder --regid=coder --init-groups /bin/sh -c '
      # Nothing runs yet: what is left in /tmp comes from the previous start.
      find /tmp -mindepth 1 -delete || true
      # The toolchain lives in the home, so that updates survive a restart.
      if [ ! -d "$RUSTUP_HOME" ]; then
        rm -rf "$RUSTUP_HOME.new"
        cp -a /opt/rustup "$RUSTUP_HOME.new" && mv "$RUSTUP_HOME.new" "$RUSTUP_HOME"
      fi
      exec /bin/sh -c "$CODER_INIT_SCRIPT"
    '
  EOT
  ]
  env = [
    "HOME=/home/coder",
    "USER=coder",
    # /var/tmp, used by SQLite, is on Docker's own storage.
    "TMPDIR=/tmp",
    "RUSTUP_HOME=/home/coder/.rustup",
    "CODER_AGENT_TOKEN=${coder_agent.main.token}",
    "CODER_INIT_SCRIPT=${coder_agent.main.init_script}",
  ]

  volumes {
    container_path = "/home/coder"
    host_path      = "${local.data_path}/home"
  }
  # cargo-mutants copies the whole tree to /tmp.
  volumes {
    container_path = "/tmp"
    host_path      = "${local.data_path}/tmp"
  }

  networks_advanced {
    name = docker_network.workspace.name
  }
}
