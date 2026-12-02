# log-daemon

A small system logger. It takes what programs send to `/dev/log` and what
the kernel says, and writes plain text: one file per program.

    /var/log/
      kernel.log            the kernel, this boot
      kernel.previous.log   the boot before
      logins.log            logins, sudo, password changes
      services/
        iwd.log             one file per program
        bluetoothd.log
        ...

A line is a time and the message. Errors and warnings are marked:

    2026-12-01 23:20:46 hello
    2026-12-01 23:20:46 [error] it broke
    2026-12-01 23:20:47 (the line above came 999 more times)

What it does:

- **One file per program**, named after the program. Nothing is sorted
  into categories and nothing is stored twice.
- **Keeps files in check itself**: a new file by size, or each boot, day,
  week or month, with as many old ones kept as you say. The defaults are
  in one place and any program can have its own rule, or be thrown away.
- **Collapses repeats**, so a program stuck in a loop costs two lines.
- **Trims other programs' files too** (`wtmp` and the like), if listed.
- Runs as root without any of root's powers, and can only write in its
  log folder (Landlock).

## Reading

The files are plain text; `less /var/log/services/iwd.log` works. Or:

    log-daemon list                 the logs, their sizes, when they last changed
    log-daemon show iwd             print one (also: kernel, logins)
    log-daemon show iwd -n 50       its last 50 lines
    log-daemon show kernel --previous
    log-daemon follow iwd           lines as they come
    log-daemon follow               every log, each line labelled
    log-daemon errors               everything marked [error] since boot
    log-daemon errors --all

## Configuration

`/etc/log-daemon.toml`; every setting is optional. See
[config.example.toml](config.example.toml).

    [services]              # every program, unless it has its own section
    max-size = "5M"
    keep = 1

    [kernel]
    new-file = "boot"

    [program.earlyoom]
    max-size = "1M"

    [program.chatty-thing]
    discard = true

`log-daemon check-config` reads the file and says in words what will
happen. A mistake in the file is refused at startup (exit status 78); on a
reload (`SIGHUP`) the old rules stay.

## Running

    log-daemon [--config FILE] [--ready-fd N]

It needs root to listen on `/dev/log` and read `/dev/kmsg`. The package
ships a service file for supervisor (init-sv), which also answers to
`syslog`.

## Notes

- Any local program can write to `/dev/log` under any name. Names are
  cleaned before they become file names, and at most 2000 program files
  are made; after that, new names share `services/other.log`.
- Messages from the `auth` facilities go to `logins.log`, which only root
  can read. Everything else is readable by all users.
- Network logging (receiving or sending) isn't there.

## Building

    cargo build --release

Arch-based systems: `cd packaging && makepkg -si`.

## License

GPL-3.0-or-later
