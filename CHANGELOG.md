# Changelog

## 0.1.2

- Windows: the program no longer needs the Visual C++ runtime. Without it, earlier versions did not start.

## 0.1.1

- Windows: saving waits up to 1.5 seconds when another program, such as a backup tool, holds
  `state.json`. If that is not enough, the buyer sees that no order was created and there is nothing
  to pay, instead of a general error.
- Linux and macOS: SIGTERM, which systemd sends, now stops satstall the same way as Ctrl+C.
- The Linux program is built on Ubuntu 22.04 so that it runs with older versions of glibc.
- README: order links in proxy error logs, and how to raise the address counter after restoring an
  old backup.

## 0.1.0

- First version.
