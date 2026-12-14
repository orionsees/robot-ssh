<div align="center">

<img src="assets/logo.svg" alt="Robot SSH logo" width="128" height="128">

# Robot SSH

**Reach every robot in your fleet by name, even when its IP changes.**

`ssh charizard` just works: no IP lookups, no editing `~/.ssh/config` by hand.

[![Latest release](https://img.shields.io/github/v/release/orionsees/robot-ssh?label=release&color=2563EB)](https://github.com/orionsees/robot-ssh/releases/latest)
[![Release build](https://img.shields.io/github/actions/workflow/status/orionsees/robot-ssh/release.yml?label=build)](https://github.com/orionsees/robot-ssh/actions/workflows/release.yml)
![Platform](https://img.shields.io/badge/platform-Linux%20x86__64%20%7C%20aarch64-14B8A6)
![Built with Rust](https://img.shields.io/badge/built%20with-Rust-orange)

</div>

---

## Requirements

- Linux (x86_64 or aarch64), desktop or headless
- `openssh-client` and `iproute2`:

  ```bash
  sudo apt install openssh-client iproute2
  ```

- A **fleet directory**: `robots.conf` (one `NAME USER` per line) and `known_hosts_robots` (the robots' host keys)

## Install

Download the latest release:

```bash
mkdir -p ~/.local/bin
curl -fL -o ~/.local/bin/robot-ssh-gui \
  https://github.com/orionsees/robot-ssh/releases/latest/download/robot-ssh-gui-linux-$(uname -m)
chmod +x ~/.local/bin/robot-ssh-gui
```

Then set up this PC.

**Desktop:** open the app and press **Set up this PC**.

```bash
~/.local/bin/robot-ssh-gui --fleet /path/to/fleet
```

**Headless:**

```bash
~/.local/bin/robot-ssh-gui install --fleet /path/to/fleet
```

Setup adds **Robot SSH** to your app menu and the robots to `~/.ssh/config`. Try it:

```bash
ssh <robot-name>
```

The **Terminal** button opens your desktop's default terminal (GNOME, KDE, Xfce, Cinnamon and MATE settings are read). Set `$TERMINAL` to pick another one.

## Updates

Robot SSH updates itself from the [latest release](https://github.com/orionsees/robot-ssh/releases/latest) when it starts, then asks you to restart.

| | |
|---|---|
| Update now | `robot-ssh-gui update` |
| Show the version | `robot-ssh-gui --version` |
| Turn off the check at start | `export ROBOT_SSH_GUI_NO_UPDATE=1` |

## Build from source

Needs Rust 1.95 or newer (`rustup update`).

```bash
git clone https://github.com/orionsees/robot-ssh.git
cd robot-ssh
cargo build --release
./target/release/robot-ssh-gui --fleet /path/to/fleet
```

## Uninstall

```bash
rm ~/.local/bin/robot-ssh-gui ~/.local/share/applications/robot-ssh-gui.desktop \
   ~/.local/share/icons/hicolor/256x256/apps/robot-ssh-gui.png
```

Then delete the block between `# >>> robot-ssh >>>` and `# <<< robot-ssh <<<` in `~/.ssh/config`.

---

<div align="center">
<sub>Run <code>robot-ssh-gui --help</code> for every command.</sub>
</div>
