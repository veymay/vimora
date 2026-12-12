# hicast (the wireless display engine)

Copied from the `screen-share` project (hicast 0.7.3, the command-line parts only: no GTK window, no
tray, no updater). The teacher program runs it as `python3 -m hicast --connect <ip>` to mirror the
screen to Hisense / EShare smart boards. Protocol: `docs/ESHARE_PROTOCOL.md`.

Licence: the source project states that no licence has been chosen (all rights reserved by its
author). Settle this before distributing Vimora commercially.

`fake_receiver.py` is a pretend board for testing on this computer (127.0.0.1).
