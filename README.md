# Vimora

**Free, open-source classroom management for computer labs.** A teacher sees and controls every
computer in the room from one screen. An alternative to NetSupport School and Veyon, written in
Rust for Windows and Ubuntu.

[![Latest release](https://img.shields.io/github/v/release/veymay/vimora)](https://github.com/veymay/vimora/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-7dba28)](LICENSE)

English · [O‘zbekcha](README.uz.md)

![All computers in one view](docs/screenshots/grid.jpg)

## Why

School computer labs need screen monitoring, locking and web filtering. Commercial products are
licensed per computer, which many schools cannot afford. Vimora is free, needs no server or
account, and works on the local network only.

## Features

- **Monitor:** live thumbnails of every screen (grid or list), open any one full size
- **Control:** remote mouse and keyboard, lock screens, present the teacher's screen to students
- **Communicate:** chat with students, help requests, send files
- **Restrict:** block websites (by category or your own list), search words, applications, devices
- **Maintain:** freeze computers so a restart undoes all changes, manage updates, power on/off
- **Wireless display:** mirror the teacher's screen to Hisense / EShare smart boards (Linux teacher)
- **Organise:** rooms, automatic discovery on LAN and Wi-Fi, automatic signed updates
- Uzbek, English and Russian interface; dark and light themes

| Light theme | List view | Blocking |
|---|---|---|
| ![Light theme](docs/screenshots/light.jpg) | ![List view](docs/screenshots/list.jpg) | ![Blocking](docs/screenshots/block.jpg) |

## Install

Download from [Releases](https://github.com/veymay/vimora/releases/latest). There are two programs:

| Computer | Windows | Ubuntu 22.04+ |
|---|---|---|
| Teacher | `vimora-…-windows-x64-setup.exe` → **Teacher** | `vimora-teacher_…_amd64.deb` |
| Student | `vimora-…-windows-x64-setup.exe` → **Student** | `vimora-student_…_amd64.deb` |

```bash
sudo apt install ./vimora-student_*_amd64.deb
```

Then open the teacher program, press **Scan** and add the computers. No addresses to type.

## Security

Students are treated as the adversary: sessions are encrypted (X25519 + ChaCha20-Poly1305),
privileged commands are signed by the teacher, and updates are installed only from signed release
lists. The threat model and known limits are in [docs/SECURITY.md](docs/SECURITY.md). Report
vulnerabilities as described in [SECURITY.md](SECURITY.md).

## Good to know

- The project is young and is being tried in real classrooms. Please
  [open an issue](https://github.com/veymay/vimora/issues) when something breaks.
- Freeze mode needs Windows Enterprise or Education (UWF); Ubuntu uses `overlayroot`.
- Ubuntu student computers must use an X11 session (the installer sets this up).
- Ports: teacher **TCP 47801**, student **UDP 47800**. Installers configure the firewall.

## Development

You need [Rust](https://rustup.rs).

```bash
VIMORA_DEMO=14 cargo run -p vimora-teacher                  # teacher with fake computers
cargo run -p vimora-student -- --server 127.0.0.1:47801     # student, for testing
cargo test --workspace
```

`./build.sh` on Ubuntu builds the `.deb` packages and the Windows installer into `dist/`;
`build.bat` builds the installer on Windows.

See [CONTRIBUTING.md](CONTRIBUTING.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## License

[MIT](LICENSE), with one exception: the wireless display engine in
[`third_party/hicast`](third_party/hicast) comes from a separate project that has not chosen a
license yet, so the MIT license does **not** cover that folder.

Icons: [Lucide](https://lucide.dev) (ISC). Fonts are under the SIL Open Font License.
