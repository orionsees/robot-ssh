# robot-ssh-gui

Reach robots by name (`ssh charizard`) even though their IPs change.

## Install (Linux, x86_64 or aarch64)

```bash
sudo apt install openssh-client iproute2
mkdir -p ~/.local/bin
curl -fL -o ~/.local/bin/robot-ssh-gui \
  https://github.com/orionsees/robot-ssh/releases/latest/download/robot-ssh-gui-linux-$(uname -m)
chmod +x ~/.local/bin/robot-ssh-gui
~/.local/bin/robot-ssh-gui --fleet /path/to/fleet
```

Press **Set up this PC**. On a headless PC run `robot-ssh-gui install --fleet /path/to/fleet` instead.

## Updates

The app updates itself from this repo's releases when it starts. Run `robot-ssh-gui update` to update from the command line, or set `ROBOT_SSH_GUI_NO_UPDATE=1` to turn off the check at start.

## Build from source

```bash
cargo build --release
./target/release/robot-ssh-gui --fleet /path/to/fleet
```
