# robot-ssh-gui

A desktop app (Rust + egui) that sets a PC up to reach a robot fleet by name
(`ssh charizard`) even though the robots' IPs change, and manages which PCs may
log in. It does everything [`robot-ssh`](../robot-ssh) does, in one binary with
no Python. The same binary is also the ssh `ProxyCommand` that finds the robots.

It works with **any fleet directory** in the robot-ssh format:

- `robots.conf`: one `NAME USER` per line
- `known_hosts_robots`: the robots' SSH host keys (public), keyed by name

It reads and writes the same per-PC files as robot-ssh
(`~/.ssh/known_hosts_robots`, `~/.cache/robot-ssh/last-ip.json`, and the
`# >>> robot-ssh >>>` block in `~/.ssh/config`), so you can switch between the
two tools. Whichever one ran "install" last owns the ssh block.

## Build and run

```bash
sudo apt install openssh-client iproute2     # usually already there
cargo build --release
./target/release/robot-ssh-gui --fleet ../robot-ssh
```

Then press **Set up this PC**. That copies the binary to
`~/.local/bin/robot-ssh-gui` (the ProxyCommand) and adds a "Robot SSH" entry to
the app menu, so later you can open it from there. The app remembers the last
fleet. Without `--fleet` it also looks at the fleet named in `~/.ssh/config`
and searches upward from the working directory.

## What's in the GUI

| Page | What you can do |
|---|---|
| **Robots** | Address and login state of every robot, checked in parallel. Open a terminal or VS Code on a robot. **Add robot** (looks up the host key and shows its fingerprint before you trust it). Authorize, enable shutdown, shut down, re-register after a reflash, remove. Banners tell you when this PC isn't set up or a robot refuses its key. |
| **Setup** | Runs the five install steps (dependencies, ssh helper, host keys, ssh key, ssh config block with a backup). The doctor checks each come with a one-click fix. |
| **Access** | This PC's key (copy it). **Grant** another PC's key to chosen robots. List the keys each robot accepts and revoke them on one robot or everywhere; it refuses to lock this PC out unless you confirm. **Revoke a lost PC** by comment, fingerprint or key. |
| **Network** | Scans this PC's subnets for SSH hosts and names the ones that are robots. Unknown hosts get an **Add as robot** button. |
| **Fleet & git** | Open another fleet directory or create a new one. View `robots.conf`. **Pull and set up again**, or **commit and push** just the two fleet files (anything else you have staged stays staged). |

Passwords are never stored. **Authorize** hands the robot password to ssh
through the app's askpass mode. **Enable shutdown** pipes the sudo password over
the ssh connection to `sudo -S`. Before installing, the sudoers rule is checked
with `visudo`.

## Command line (headless PCs)

```
robot-ssh-gui install [--fleet DIR]    set up this PC
robot-ssh-gui status | doctor          like robot-ssh status / doctor
robot-ssh-gui add-robot NAME USER IP   / remove-robot NAME
robot-ssh-gui keys | grant KEY | revoke WHO [ROBOT...]
robot-ssh-gui scan | locate NAME
robot-ssh-gui proxy NAME PORT          the ssh ProxyCommand
```

## Code

- `src/finder.rs`: locate robots by host key (port of `find-robot`), the relay
- `src/fleet.rs`: fleet files and public-key parsing
- `src/sshconf.rs`: the `~/.ssh/config` block (same rules as robot-ssh)
- `src/ops.rs`: install, doctor, status, authorize, grant, revoke, keys, add/remove, shutdown, git
- `src/app.rs`: the GUI; slow work runs on threads that write into shared state
