# caffeinate2

![logo](https://randomblock1.com/assets/images/caffeinate2.svg)

Keeps a Mac awake, even with its lid closed. Three programs share one small root helper:

- **`caffeinate2`**, a drop-in for Apple's `caffeinate`, with a few extra options;
- **`caff`**, the full command line: friendlier durations, detached sessions, status, settings;
- **caffeinate2.app**, a menu bar app that can also keep other programs running with the lid
  closed (App Watcher).

An ordinary keep-awake request cannot survive closing the lid. **Lid-Closed Mode** can, through
the helper, which is installed only when you ask and stops at a battery floor or when the Mac
gets too hot unless you say otherwise.

- [Install](#install)
- [caffeinate2: the drop-in](#caffeinate2-the-drop-in)
- [caff](#caff)
- [The menu bar app](#the-menu-bar-app)
- [Lid-Closed Mode and its limits](#lid-closed-mode-and-its-limits)
- [config.toml](#configtoml)
- [Status JSON](#status-json)
- [Security model](#security-model)
- [Logs and profiling](#logs-and-profiling)
- [Upgrading from 0.9](#upgrading-from-09)
- [Uninstall](#uninstall)
- [Development](#development)

## Install

Apple silicon, macOS 15 or later.

**Homebrew**

    brew install randomblock1/tap/caffeinate2                # caffeinate2, caff, completions, man pages
    brew install --cask randomblock1/tap/caffeinate2-app     # caffeinate2.app, the menu bar app

The formula keeps `caffeinate2-helper` off your PATH, in its `libexec`. Both install from the
release tarball below. The app is signed ad hoc, not notarized, so the cask clears its quarantine
flag; otherwise macOS would refuse to open it.

**Download**: `caffeinate2-vX.Y.Z-aarch64-apple-darwin.tar.gz` from
[GitHub Releases](https://github.com/randomblock1/caffeinate2/releases/latest). Fetch it with
`curl -LO`: the binaries are signed ad hoc, so a browser download is quarantined and macOS
refuses to run it. Then check it:

    shasum -a 256 -c caffeinate2-vX.Y.Z-aarch64-apple-darwin.tar.gz.sha256
    gh attestation verify caffeinate2-vX.Y.Z-aarch64-apple-darwin.tar.gz --repo randomblock1/caffeinate2

It holds `caffeinate2`, `caff`, `caffeinate2-helper`, `caffeinate2-tray`, `caffeinate2.app`
(the same four binaries inside), `completions/` (`_caff`, `caff.bash`, `caff.fish`),
`man/man1/caff.1` and a `caff-<subcommand>.1` page for each subcommand, `README.md` and
`LICENSE.txt`. Keep the four binaries in one directory: `caff` finds the helper and the menu bar
app next to itself.

**Cargo**

    cargo install --locked caffeinate2 caffeinate2-helper caffeinate2-tray

The `caffeinate2` package alone installs `caffeinate2` and `caff`. Cargo cannot build
caffeinate2.app, so `caffeinate2-tray` runs as a bare binary: it sends no notifications, and
Start at Login uses a LaunchAgent instead of the app's own login item
([details](#start-at-login)). Completions and man pages are built from a clone
([Development](#development)).

**The helper.** Lid-Closed Mode needs a root helper, which nothing installs on its own:

    caff helper install      # once; asks for your password in the terminal

The menu bar app offers the same (**Install Helper…**, with the macOS administrator dialog) when
you first turn on Lid-Closed Mode or App Watcher. After upgrading caffeinate2, run
`caff helper install` again: `caff status` and the menu say when the installed helper is out of
date.

## caffeinate2: the drop-in

`caffeinate2` is compatible with `/usr/bin/caffeinate`, not a bug-for-bug copy: every command
line Apple's tool accepts (`-d -i -m -s -u`, `-t SECS`, `-w PID`, a command and its arguments,
clustered flags) keeps its meaning, with the same assertions, process model, output and exit
statuses. A differential test runs that space against `/usr/bin/caffeinate`. So
`alias caffeinate=caffeinate2` is safe.

    caffeinate2 make              # prevent idle sleep while make runs
    caffeinate2 -d -t 600         # keep the display on for 600 seconds
    caffeinate2 -e -w 4242        # stay awake, lid closed too, until process 4242 exits

Where it differs from Apple's tool:

- Numbers are strict. `-t` takes decimal seconds or a duration with units (`-t 10m`,
  `-t 1h30m`, `-t "1 hour 30 minutes"`, as in caffeinate2 0.9; Apple reads `10m` as 10 seconds),
  and `-w` a decimal pid. Hex, octal (`08`), signs and trailing garbage are usage errors
  (exit 1) instead of silently meaning something else.
- `-u` gives only its own assertion the 5 s default timeout, not the ones created after it.
- It has options of its own:

| Option | Meaning |
|---|---|
| `-e`, `--lid-closed` | Lid-Closed Mode through the helper. Alone it takes no IOKit assertion. `--entirely` (0.9's name) still works. |
| `--battery-floor PCT\|off` | With `-e`: stop at this charge on battery (default 15). |
| `--no-thermal-limit` | With `-e`: keep going when the Mac gets too hot. |
| `--resume` | With `-e`: pause at a limit and resume once it clears (the default). |
| `--no-resume` | With `-e`: stop at a limit and stay stopped. |
| `--shell` | Run the command words as one `/bin/sh -c` script. |
| `--drop-root` | Under `sudo`, run the command as the invoking user. |
| `--dry-run` | Hold nothing; only run the command or wait. |
| `-v`, `--verbose` | Say on stderr what is held. |
| `-h`, `--help` / `-V`, `--version` | Help or version on stdout. |

Long names follow 0.9: `--display`, `--disk`, `--system` (`-i`), `--system-on-ac` (`-s`),
`--user-active`, `--timeout`, `--waitfor`.

The drop-in does not read [config.toml](#configtoml): `-e` uses the default limits, changed only
by the options above. With a command, the command starts only once the helper has accepted the
hold (exit 1 if it refuses); without one, a hold that ends early (a limit, `pmset`, the helper
gone) exits 3. Like Apple's, its `-t` counts only time awake.

It has no subcommands. 0.9's action flags print one line and exit 64:

    $ caffeinate2 --status
    caffeinate2: --status is now 'caff status'

| 0.9 flag | Now |
|---|---|
| `--status` | `caff status` |
| `--install-helper`, `--install-helper-internal` | `caff helper install` |
| `--uninstall-helper` | `caff helper uninstall` |

## caff

    caff [OPTIONS] [WHEN] [--] [COMMAND [ARG]...]
    caff status [-v] [-j] [-w]
    caff start [OPTIONS] [WHEN]      caff list [-j]      caff stop [ID | --all]
    caff config path | show | init | get KEY | set KEY VALUE | edit | validate
    caff helper install | uninstall
    caff menu-bar start | stop | restart | status | enable | disable

Every subcommand takes `-h`. A subcommand is recognised only as the first word after the global
options (`--config PATH`, `-q`); put `--` before a program named like one (`caff -- status`).

    caff 2h make -j8              # stay awake while make runs, for at most 2 h
    caff 1 hour 30 minutes        # stay awake for 90 minutes (caff 90 is 90 seconds)
    caff until 5pm                # until the next 17:00, local time
    caff -d -w 4242               # keep the screen on until process 4242 exits
    caff -e -- ./train.sh         # keep running with the lid closed while the script runs
    caff -c 'make && make test'   # one /bin/sh -c script
    caff status --json            # what keeps the Mac awake, and why

| Short | Long | Meaning |
|---|---|---|
| `-i` | `--idle` | Prevent idle sleep. The default when none of `-d -i -m -s -u -e` is given. |
| `-d` | `--display` | Keep the display on. |
| `-m` | `--disk` | Keep disks from idling. |
| `-s` | `--system` | Prevent system sleep; macOS honours it on AC power only. |
| `-u` | `--user-active` | Act as if the user is active (display on and unlocked), for the whole run. |
| `-e` | `--lid-closed` | [Lid-Closed Mode](#lid-closed-mode--e). Does not imply `-i`. `--entirely` still works. |
| | `--battery-floor PCT\|off` | With `-e`, this run only: stop on battery at PCT% or below. |
| | `--no-thermal-limit` | With `-e`, this run only: keep going when the Mac gets too hot. |
| | `--resume` | With `-e`, this run only: resume by itself once a limit clears (the default). |
| | `--no-resume` | With `-e`, this run only: stay stopped after a limit until started again. |
| `-t` | `--timeout WHEN` | The same as a positional `WHEN`, as one argument (quote one with spaces). |
| `-w` | `--wait PID` | Stop when process PID exits. Not with a command. |
| `-c` | `--shell` | Run the command words, joined by spaces, as one `/bin/sh -c` script. |
| `-q` | `--quiet` | Print only errors and warnings. |
| | `--config PATH` | Use this settings file (also `CAFF_CONFIG`). |
| `-h`, `-V` | `--help`, `--version` | On stdout. |

### WHEN

- A bare number is seconds: `90`.
- A duration is one or more parts, each a number (decimals allowed) and a unit, separated by
  nothing, spaces, a comma, or `and`: `45s`, `10m`, `1h30m`, `1.5h`, `1h 30m`, `2w`,
  `"1 hour and 30 minutes"`. Units, any case: `s sec secs second seconds`, `m min mins minute
  minutes`, `h hr hrs hour hours`, `d day days`, `w wk wks week weeks`, each at most once.
- A clock time is the next time the local clock reads it: `until 17:30`, `until 5pm`,
  `until 5:30pm` (`until` may be left out). Its length is fixed when caff starts.
- The total is rounded to the second and must be 1 s to 365 days; leave `WHEN` out to stay awake
  until stopped.
- `WHEN` may span several arguments: caff takes the longest run of up to 8 arguments that reads
  as one, and the rest is the command. `caff 5 make` runs `make` for at most 5 s; `caff -- 2h`
  runs a program named `2h`. Giving `WHEN` twice, or `-t 5 s` (ambiguous), is a usage error.
- caff's limits count time asleep: the hour of `caff 1h` includes time the Mac slept.

### Running a command

caff starts the command as its child, with caff's environment, working directory, terminal,
process group and file descriptors: fds 0 to 2 and every fd of 3 or more that caff was given
(`caff make 3>log`, a make jobserver), never one caff opened itself. Options stop at the
command, so `caff 2h make -j8` passes `-j8` to make.

The hold ends at the first of: the command exits, `WHEN` elapses, or Lid-Closed Mode stops. When
`WHEN` elapses first the command keeps running and caff waits for it. INT, QUIT, TERM and HUP
sent to caff are passed on (a terminal's Ctrl-C already reaches the command), and caff then
exits with the command's status or dies by its signal. Ctrl-Z stops both; the hold stays.

caff never writes to stdout while running. Without a command, and only when stderr is a
terminal, it prints one line such as
`caff: keeping this Mac awake (display on) for 1h30m. Press Ctrl-C to stop.`

| Exit status | When |
|---|---|
| 0 | `WHEN` elapsed, or the `-w` process exited |
| the command's | with a command, always, even when Lid-Closed Mode stopped early (said on stderr) |
| 1 | could not start: no process with the `-w` pid, an assertion failed, the helper is missing or refused, a limit had already tripped, or macOS is older than 15 |
| 2 | usage error |
| 3 | without a command: Lid-Closed Mode stopped early (battery, heat, `pmset`, or the helper went away) |
| 126, 127 | the command could not be run, or was not found |

### Lid-Closed Mode (`-e`)

`caff -e` asks the helper to turn sleep off until the run ends. It holds nothing else, so add
`-d` to keep the display on too. Its limits come from `[lid_closed]` in
[config.toml](#configtoml), read when caff starts, with this run's `--battery-floor`,
`--no-thermal-limit`, `--resume` and `--no-resume` on top. `-e` never installs the helper and never asks for a
password; without the helper it prints

    caff: Lid-Closed Mode (-e) needs the caffeinate2 helper, which is not installed.
    caff: install it once with: caff helper install

and exits 1 before starting the command. A limit already tripped at the start starts the hold
paused and runs the command anyway; with resume off (`--no-resume`, or `resume = false`) it
refuses the run (exit 1).

### Detached sessions

`caff start [OPTIONS] [WHEN]` keeps the Mac awake in the background, detached from the
terminal, with the same options as a run but no command. It prints
`Started session 1 (pid 4242). Stop it with: caff stop 1` once everything is held, and fails
there instead if a hold cannot be taken. `caff list` (`-j` for a JSON array) shows the
sessions, `caff stop ID` stops one, `caff stop` the only one, `caff stop --all` every one. The
menu bar app lists them too, each with **Stop Session**.

### caff status

`caff status` reports what keeps the Mac awake: each assertion with the program it belongs to
and whether Lid-Closed Mode covers it (and why not), the helper and its holds, the limits a new
hold gets and which are defaults, the menu bar app and the settings file. `-v` adds system
programs, each hold's program, and each assertion's age and holder. On a terminal, section names
are bold and details dim, unless `NO_COLOR` is set or `TERM` is `dumb`. The human format may
change between releases:

```
Sleep            prevented: idle sleep, display sleep, disk idle; lid closed, staying awake (SleepDisabled on, set by caffeinate2)
Power            AC power, battery 63%; thermal nominal
Helper           current (protocol 3)
Lid-Closed Mode  4 holds
  #3   caff: make                by pid 4242                 active   1h 30m left   floor 15%, sleeps when hot
  #4   menu bar: claude          by pid 3311 for pid 63750   active                 floor 15%, sleeps when hot
  #5   menu bar: Google Chrome   by pid 3311 for pid 9001    active                 floor 15%, sleeps when hot
  #6   menu bar: train.sh        by pid 3311 for pid 700     active                 floor 15%, sleeps when hot
Limits           battery floor 20%, sleep when hot, auto-resume; defaults: sleep_when_hot, resume (bad value)
Keeping awake
  train.sh (pid 700)         idle sleep       Lid-Closed Mode
  Spotify (pid 812)          BackgroundTask
  Spotify (pid 812)          display          not in Lid-Closed Mode: ignored by App Watcher
  make (pid 4243)            idle sleep       Lid-Closed Mode
  rsync (pid 5000)           disk idle
  Google Chrome (pid 9010)   display          Lid-Closed Mode
  claude (pid 63750)         idle sleep       Lid-Closed Mode
Menu bar         running (pid 3311); starts at login
Settings         ~/Library/Application Support/caffeinate2/config.toml (bad values at their defaults: lid_closed.resume (line 11))
```

`-j` (`--json`) prints the [JSON document](#status-json). `-w` (`--watch`) keeps running and
prints the status again whenever it changes, until interrupted: on a terminal it redraws in
place; to a pipe or file each status follows the last after a blank line; with `-j` it prints
one compact document per line (NDJSON), only when something besides `generated_at` changed. It
hears power, heat, assertion, helper and settings changes as they happen, and re-reads every
10 s in case it missed one.

Exit status: 0; 1 when the assertions could not be read or stdout could not be written; 2 for a
usage error. Helper problems are data, not failures.

### caff config

Reads and edits [config.toml](#configtoml) (or the file `--config` or `CAFF_CONFIG` names):

| Command | Does |
|---|---|
| `path` | Print the file's path. |
| `show` | Print every setting with its value, marking defaults. |
| `init` | Write the commented template, if there is no file. |
| `get KEY` | Print one value: `caff config get lid_closed.battery_floor`. |
| `set KEY VALUE` | Change one value (`true`, `false`, `20`, `off`, …), keeping the file's comments. |
| `edit` | Open the file in `$VISUAL`, `$EDITOR` or TextEdit. |
| `validate` | Check the file; exit 1 if anything is wrong. |

A bad value for `set` exits 1; an unknown key is a usage error (2).

### caff helper

`caff helper install` finds `caffeinate2-helper` next to `caff` (or in `../libexec`, for
Homebrew) and runs `sudo caffeinate2-helper install`: the helper copies itself to
`/Library/PrivilegedHelperTools/caffeinate2-helper`, registers a launchd daemon and checks that
it answers. It needs a terminal, and asks nothing when the installed helper is already current.

```
$ caff helper install
caffeinate2 needs administrator rights to install its helper:
  /opt/homebrew/Cellar/caffeinate2/1.0.0/libexec/caffeinate2-helper → /Library/PrivilegedHelperTools/caffeinate2-helper
Password for <user>, to install caffeinate2-helper:
Installed caffeinate2-helper 1.0.0 (build 6830bc679d2b).
```

macOS then shows a "Background Items Added" notification. If the helper is switched off in
System Settings > General > Login Items & Extensions, caff and the menu say it is not running.
`caff helper uninstall` stops it, turns sleep back on if it had turned sleep off, and removes its
files. Both also remove a 0.9 helper ([Upgrading from 0.9](#upgrading-from-09)).

### caff menu-bar

`caff menu-bar start` starts the menu bar app and waits for it to come up: through launchd when
its LaunchAgent is loaded (so launchd still restarts it after a crash), else by opening
caffeinate2.app when the app registered itself for login, else by running the `caffeinate2-tray`
next to `caff` in the background, else by opening caffeinate2.app from `/Applications` or
`~/Applications`. `stop` quits it as its Quit row would, also when launchd started it (a clean
quit is not restarted). `restart` does both, for picking up a new build. `status` prints
`Running: yes (pid N)` or `Running: no`, then `Start at Login:` with `on`, `off` or
`broken: <path> is missing`.

`enable` writes the LaunchAgent
`~/Library/LaunchAgents/com.randomblock1.caffeinate2.tray.plist` for the `caffeinate2-tray`
next to `caff` and loads it, which also starts the menu bar app now. `disable` unloads it
(quitting a menu bar app that launchd started) and removes it. This is for a bare
`caffeinate2-tray` (Cargo, the tarball's loose binaries); caffeinate2.app has its own
[Start at Login](#start-at-login). `SMAppService` tells only the app itself whether it is
registered, so the app records it in `login-item.json` beside the settings file, and `status`
(and `caff status`) report it: `on, registered by caffeinate2.app (SMAppService)`. Without a
`caffeinate2-tray` next to `caff` (as under Homebrew, whose formula has no menu bar app),
`enable` points at the installed app's own Start at Login, or at the cask that installs it.

## The menu bar app

Open caffeinate2.app, or run `caffeinate2-tray` (it stays in the terminal it was started from).
Only one runs at a time.

**The icon** is an outline cup while the Mac sleeps normally and a filled cup while it is kept
awake: by your session, by any Lid-Closed Mode hold, or because sleep is turned off. A bar under
the cup means your own session (Keep Awake) runs. Lid-Closed Mode looks the same; the menu's
first line and the tooltip say which. A dot means a problem row
in the menu: amber for something to set up or a limit that stopped Lid-Closed Mode, red for a
failure or sleep turned off with no caffeinate2 hold needing it. A timed session shows its time
left beside the icon (`42m`, `1h 29m`).

**Clicks.** A left click starts your session (until you stop it) or stops it. A right click,
Control-click or Option-click opens the menu; with **Left-Click Opens Menu** a left click does
too. **Click Also Stops Programs** (shown while App Watcher is on) makes the left click also
ignore App Watcher's programs This Time.

**The menu**, top to bottom:

- **Keep Awake** / **Stop Keeping Awake**, and **Keep Awake For ▸** (15 Minutes to 8 Hours, your
  two latest custom values, **Custom…**). Custom… takes a duration (`45m`, `1h 30m`; a bare
  number is refused, and the line under the field says what is wrong with one it cannot use,
  such as `366d` or `1h 1h`) or a clock time (`17:30`, `5:30pm`). While your session runs,
  **Change Time ▸** gives it a new length from now (or **Until Stopped**, for a timed one).
- **Keep Screen On** and **Lid-Closed Mode**, which apply to your session.
- **Lid-Closed Safety ▸**: **Battery Floor** (Off, 10, 15, 20, 30%, Custom…), **Sleep When
  Hot**, **Auto-Resume**: the [limits](#lid-closed-mode-and-its-limits) of every hold.
- **More Options ▸**: Keep Screen Unlocked, Only When Plugged In, Keep Disks Spinning, Open
  Settings File (TextEdit when nothing else opens `.toml`), and **Uninstall Helper…** when it is
  installed.
- **Also Keeping Awake**: `caff -e` runs and `caff start` sessions, with their pid, time left and
  whether they are in Lid-Closed Mode, kept current while the menu is open; a session's row has
  **Stop Session**. Past eight rows the rest go under **N More ▸**, as for programs.
- **App Watcher** (below).
- **Start at Login**, **Left-Click Opens Menu**, **Click Also Stops Programs**, **About
  caffeinate2**, **Quit caffeinate2** (which releases everything).

Rows appear only while they matter: the battery against its floor while Lid-Closed Mode runs on
battery, "Your Mac Is Running Hot", "Screen hold paused while lid is closed". Problems are rows
too, never dialogs: **Install Helper…** / **Update Helper…** (the macOS administrator dialog),
**Helper Isn't Running** (opens Login Items & Extensions) with **Check Again**, **Resume
Lid-Closed Mode** after a limit stopped it, "Your Mac Won't Sleep, Even With the Lid Closed"
when sleep was turned off outside caffeinate2 (click to copy `sudo pmset -a disablesleep 0`), and
settings file errors (click to open the file).

**App Watcher** (**Watch Active Apps**, off on a fresh install) gives every program of yours that
keeps the Mac awake (an idle, display or system sleep assertion) its own Lid-Closed Mode hold,
so Claude Code, `caffeinate -i` or a video keep running when the lid closes. System programs
(other users', macOS daemons and agents, and the apps that ship with macOS such as Safari,
Music and Siri) are left alone; Apple apps you install, such as Xcode, are yours. A hold starts
only while the Mac is fully awake (lid open, an external display on power, or another
caffeinate2 hold active), so a dark wake never turns sleep off; it lasts through a lid close and
ends about 10 s after the program stops asserting. Each program has a row with **Ignore ▸ This
Time** (until it stops asserting), **For 1 Hour**, **For 8 Hours** or **Always**; ignored ones
offer **Stop Ignoring**, and **Ignored Programs ▸** lists them. With App Watcher off, the programs
keeping the Mac awake are still listed. A long list shows its first 8 rows and the rest under
**N More ▸**.

**About caffeinate2** opens a window with the version, build, macOS version, helper state,
session, options, limits, holds, power, sleep setting, settings file and current errors, with
**Copy Diagnostics** for a bug report.

**Notifications** (only when running from caffeinate2.app): Lid-Closed Mode paused or stopped by
the battery floor or heat, and a timed Keep Awake ending.

### Start at Login

From caffeinate2.app, Start at Login registers the app as its own login item (`SMAppService`),
listed in System Settings > General > Login Items & Extensions; macOS may ask you to allow it
there. It removes any LaunchAgent, so the app never starts twice, and records its registration
in `login-item.json` for `caff menu-bar status` and `caff status`. A bare `caffeinate2-tray`
writes the LaunchAgent that `caff menu-bar enable` writes. A [dev instance](#development) hides the
item.

## Lid-Closed Mode and its limits

An IOKit assertion (what `caffeinate` makes) does not cover the lid: macOS sleeps when the lid
closes, whatever is held. Lid-Closed Mode turns sleep off instead (`SleepDisabled`, what
`pmset disablesleep` sets) for as long as a hold lasts, and only the helper can do that.
`caff -e`, `caffeinate2 -e`, the menu's Lid-Closed Mode and App Watcher each take holds. When the
last hold goes, the helper turns sleep back on, and puts the Mac to sleep if the lid is closed,
as closing it would have.

While sleep is off, macOS also skips its own low-battery and thermal-emergency sleep, so every
hold carries limits, set in `[lid_closed]` of [config.toml](#configtoml) (and the menu's
Lid-Closed Safety), or per run:

| Limit | Default | Key | Per run |
|---|---|---|---|
| Battery floor: on battery at or below this charge, the hold stops. An unreadable battery never trips it. | 15% | `battery_floor` (1 to 100, or `"off"`) | `--battery-floor` |
| Heat: at macOS's top thermal pressure level (`sleeping`), the hold stops so the Mac can sleep. | on | `sleep_when_hot` | `--no-thermal-limit` |
| After a stop: pause and resume by itself, or stay stopped until started again. | pause and resume | `resume` | `--resume`, `--no-resume` |

A paused hold resumes after at least 60 s once its limit clears: a battery pause once the Mac is
on AC, or, still unplugged, once the charge is back 5 points above the floor (20% for a 15%
floor; a floor above 95% resumes on AC only); a heat pause once it has cooled and the lid is
open (or the power source changed between AC and battery since the pause), so a Mac that
overheated in a bag stays asleep. The limits are checked again on every power, heat and lid
change, so a resumed hold pauses again if its limit trips again. A lid closed on
an external display does not count as open, because a dark wake (Power Nap) there reads cool
too. There are no scheduled wakes.

The helper turns sleep off through a private macOS call, `IOPMSetSystemPowerSetting`. If a
future macOS drops it, the helper still starts but refuses every hold: `caff -e` and the menu
say Lid-Closed Mode is not supported, `caff status` says so on its Helper line (and
`helper.unsupported` in the JSON), and `caff helper uninstall` still removes it.

## config.toml

The menu bar app and `caff` share
`~/Library/Application Support/caffeinate2/config.toml`; `--config` or `CAFF_CONFIG` names
another file. It is written by the menu's first change, `caff config init` or `caff config set`,
and Open Settings File creates it, all from this template:

```toml
# caffeinate2 settings, shared by the menu bar app and caff. Edit freely: the menu bar
# applies changes within 2 seconds of saving.

recent = []                      # last Custom… durations, newest first, at most 2 (managed by the menu)

[options]                        # what "Keep Awake" keeps awake
screen_on = false                # Keep Screen On        (-d)
lid_closed = false               # Lid-Closed Mode       (-e, needs the helper)
screen_unlocked = false          # Keep Screen Unlocked  (-u)
plugged_in_only = false          # Only When Plugged In  (-s instead of -i; nothing is held on battery)
disks = false                    # Keep Disks Spinning   (-m)
click_stops_programs = false     # a left click also stops the programs App Watcher keeps running
left_click_opens_menu = false    # a left click opens the menu instead of starting or stopping

[watch]                          # App Watcher
enabled = false                  # Watch Active Apps: programs keeping the Mac awake get Lid-Closed Mode

[lid_closed]                     # limits of every Lid-Closed Mode hold, from the menu bar and caff -e
battery_floor = 15               # 1 to 100, or "off": on battery, stop at or below this percent
sleep_when_hot = true            # at macOS's top heat level, stop so the Mac can sleep
resume = true                    # after a battery or heat stop, resume by itself once allowed

# [[watch.ignore]]                             # programs App Watcher leaves alone
# program = "app:com.tinyspeck.slackmacgap"   # or "cmd:claude"
# name = "Slack"                              # display only
# until = "always"                            # or an RFC 3339 time, e.g. "2026-11-21T21:30:00-06:00"
```

`caff` reads only `[lid_closed]`, when a run starts; `caffeinate2` reads nothing.

- **Each value is checked on its own.** A bad one (`battery_floor = 0`) means that key's default,
  with a warning: on stderr from `caff -e` (`…: lid_closed.battery_floor: expected a whole number
  from 1 to 100, or "off"; using the default.`), in `caff status`, and as a menu row.
- **Unknown keys** are listed (`caff config validate`, a menu row) and kept.
- **A TOML syntax error** makes `caff -e` use the default limits, while the menu bar app keeps
  its last good settings and changes nothing in the file until it parses again.
- **Edits** from the menu and `caff config set` change the value in place, keeping comments,
  order and unknown keys.
- **`[[watch.ignore]]`** entries are the menu's ignore rules, one per program: `program` is
  `"app:<bundle id>"` or `"cmd:<name>"`, `until` is `"always"` or an RFC 3339 time with an
  offset (For 1 Hour, For 8 Hours), and both are required; `name` is for display. A rule past its
  `until` no longer applies. This Time is never written.

## Status JSON

`caff status --json` prints one pretty-printed object with `"schema": 1`. Its top-level keys:

| Key | Holds |
|---|---|
| `schema`, `generated_at` | `1`; an RFC 3339 time with milliseconds and the local offset. |
| `caffeinate2` | `version`. |
| `system` | `sleep_disabled`; `sleep_disabled_by` (`caffeinate2`, `other`, or null when sleep is on); `lid` (`open`, `closed`, null); `power` (`source`: `ac`, `battery` or null; `battery_percent`); `thermal` (`nominal`, `moderate`, `heavy`, `trapping`, `sleeping`, null); `prevented`, one boolean per kind: `idle_system_sleep`, `display_sleep`, `system_sleep`, `disk_idle`, `user_active`. |
| `assertions` | Every active assertion, by `pid`, then `type`: `pid`, `process`, `type` (the IOKit type), `kind` (one of the five above, or `other`), `name`, `details`, `created_at`, `on_behalf_of_pid`, `app` (the program it is attributed to: `pid`, `key` such as `app:com.google.Chrome` or `cmd:claude`, `name`, `bundle_id`, `path`), `system` (a system program), `lid_closed` (an active hold covers it) and `not_lid_closed`: null when covered, else why not: `kind` (not idle, display or system sleep), `system`, `watcher_off`, `ignored`, `helper` (not usable), `battery`, `thermal` or `unknown`. |
| `helper` | `state` (`current`, `stale`, `incompatible`, `not_installed`, `not_running`, `not_admin`, `unknown`), `build`, `protocol`, `error`, `unsupported` (this macOS has no private setter, so every hold is refused), `stranded` (sleep left off by a helper that is gone), and `holds` (null when the helper did not answer), each with `id`, `name`, `role` (`watch` for App Watcher, `session` for anything else), `program` (an App Watcher hold's program key), `state` (`active`, `paused_battery`, `paused_thermal`), `pid` (on whose behalf), `client_pid`, `uid`, `since`, `ends_at`, `battery_floor` (0 when off), `sleep_when_hot`, `resume`. |
| `menu_bar` | `running`, `pid`, `login_item` (`on`, `off`, `broken`; the LaunchAgent), `app_login_item` (caffeinate2.app's own login item, as the app last recorded it, or null when it is not registered: `app`, `starts`, `needs_approval`). |
| `config` | `path`, `error` (a syntax error), `exists`, `warnings` (`key`, `line`, `error`), and `lid_closed`: the `battery_floor` (0 when off), `sleep_when_hot` and `resume` a new hold gets, and the keys `defaulted` because the file sets no usable value. |

The golden files
[full.json](https://github.com/randomblock1/caffeinate2/blob/master/crates/caffeinate2-core/tests/golden/status_json/full.json)
and
[bare.json](https://github.com/randomblock1/caffeinate2/blob/master/crates/caffeinate2-core/tests/golden/status_json/bare.json)
are the machine-checked form.

    caff status --json | jq -e '.system.prevented.idle_system_sleep or .system.sleep_disabled'
    caff status --json | jq -e 'any(.assertions[]; .app.key == "cmd:claude" and .lid_closed)'

Every 1.x release emits `schema: 1`, and within it:

1. no field is removed or renamed, and none changes type, nullability or meaning;
2. new fields may appear anywhere, so ignore unknown keys;
3. string enums may gain values, so treat unknown values as "other";
4. array order is as documented (`assertions` by `pid`, then `type`).

A breaking change means `schema: 2`, only in caffeinate2 2.0.

## Security model

caffeinate2 is a developer tool for a single-user Mac whose user is an administrator.

- **Only the helper runs as root.** `caff`, `caffeinate2` and the menu bar app never do. The one
  elevation is the install, where `sudo` (or the administrator dialog, from the menu) runs
  `caffeinate2-helper install`: the helper installing a copy of itself.
- **Who can talk to it.** launchd starts the helper from `/var/run/caffeinate2-helper.sock`,
  root:admin 0660, and the helper checks every connection's credentials (`LOCAL_PEERCRED`):
  only root and members of `admin` are served. Other accounts cannot use Lid-Closed Mode.
- **What it accepts.** A private, versioned protocol of length-prefixed JSON frames (at most
  256 KiB, strictly decoded): take, update or release a hold, and read or follow the status. It
  runs nothing it is sent and changes exactly one setting, `SleepDisabled`. Other programs
  should use `caff -e` and `caff status --json`.
- **What it writes.** `/Library/PrivilegedHelperTools/caffeinate2-helper`,
  `/Library/LaunchDaemons/com.randomblock1.caffeinate2.helper.plist` (at install), and
  `/var/db/caffeinate2-helper.owned`, which records that it turned sleep off before it does so.
- **Holds cannot leak.** A hold lives on a connection, so the client's exit, crash or SIGKILL
  releases it. After a helper crash or a reboot with sleep left off, launchd restarts the
  helper, which turns sleep back on within about half a minute unless a client reconnects.
- **Your own setting wins.** A `pmset disablesleep 1` set by hand is never undone, and turning
  sleep back on by hand during a hold ends every hold.

What it does not protect against:

- **Malware running as you, at install time.** The helper is copied from a path you can write
  (`~/.cargo/bin`, `/opt/homebrew`), so installing it is as safe as running `sudo` on that file.
  Verify downloads (see [Install](#install)).
- **Malware running as you, after install.** Any administrator process can take a hold with the
  limits off and keep the Mac awake with the lid closed. It cannot do more through the helper,
  and `caff status` names every holder.
- Ending your holds (such malware can kill your processes anyway), several administrators,
  standard accounts, managed fleets, and root, kernel or physical attackers.
- Other tools writing `SleepDisabled` at the same time: there is one global setting, and
  whoever writes it last wins.

The binaries and caffeinate2.app are signed ad hoc, not with an Apple Developer ID.

## Logs and profiling

The helper, the menu bar app and `caff` log to the unified log, subsystem
`com.randomblock1.caffeinate2`, categories `helper`, `tray` and `cli`:

    log stream --predicate 'subsystem == "com.randomblock1.caffeinate2"'
    log show --last 1h --predicate 'subsystem == "com.randomblock1.caffeinate2" && category == "helper"'

`caff` also writes its log to stderr. It logs warnings and errors unless `--log-level` (off,
error, warn, info, debug or trace) or, without it, the level in `RUST_LOG` (`RUST_LOG=debug`;
per-module directives count by their level alone) says otherwise. The global flag is long-only,
since `caff status -v` means verbose output. The drop-in `caffeinate2` writes only to stderr
(`caffeinate2 -v` says what it holds) and installs no logger, so nothing runs before its fork
but its own start-up.

`CAFF_PROFILE=1` in the environment of any of the programs turns on `os_signpost` intervals
(category `PointsOfInterest`), for Instruments' os_signpost and Points of Interest instruments:
`snapshot`, `attribution`, `helper connect`, `helper request`, `helper acquire`,
`helper status`, `SleepDisabled write`, and the menu's `tray poll`, `tray update` and
`tray render`. Nothing is written unless a tool is recording.

## Upgrading from 0.9

1. Quit the 0.9 menu bar app. It reinstalls its own helper when that goes missing, and the 1.0
   app will not run beside it.
2. Install 1.0 as above. There are no cargo features any more: each program has its own package.
3. If the 0.9 helper is installed, run `caff helper install` (or `caff helper uninstall` if you
   no longer want Lid-Closed Mode). Either one stops the 0.9 daemon first, then removes its
   LaunchDaemon, its binary, its socket `/var/run/caffeinate2.sock`, its ledger
   `/var/db/caffeinate2.lock` (turning sleep back on first if 0.9 had turned it off, and keeping
   the ledger if that fails), and the `caffeinate2` group if it has no members, and prints one
   line saying what it removed. A `pmset disablesleep` you set yourself is left alone.
4. Start the menu bar app. On its first start it moves 0.9's `tray.toml` into `config.toml`
   (archived as `tray.toml.0.9-migrated`) and replaces 0.9's Start at Login
   (`~/Library/LaunchAgents/com.randomblock1.caffeinate2-tray.plist`) with its own.

What moved:

| 0.9 | 1.0 |
|---|---|
| `caffeinate2 --status`, `--install-helper`, `--uninstall-helper` | `caff status`, `caff helper install`, `caff helper uninstall` (the old flags exit 64 with the new command) |
| `caffeinate2 -e` / `--entirely` | Still works, as Lid-Closed Mode; also `caff -e` |
| `-t 10m`, `-t "1 hour 30 minutes"` | Unchanged in `caffeinate2`; `caff 10m` |
| `-w` passing on the waited process's exit status | `-w` exits 0 when the process exits, like Apple's |
| Tray modes `display`, `disk`, `system_on_ac`, `user_active`, `entirely` | `[options]` `screen_on`, `disks`, `plugged_in_only`, `screen_unlocked`, `lid_closed` |
| `upgrade_external` ("Upgrade other apps' sleep prevention") | `[watch] enabled`: App Watcher |
| `ignored_apps` | `[[watch.ignore]]` rules with `until = "always"` |
| `time_limit_secs` (the sticky time limit) | A `recent` entry in Keep Awake For |
| `wait_for_apps`, the upgrade dialog | Removed |
| `caffeinate2-tray -d`, `--install-launch-agent` and the other agent flags | caffeinate2.app, Start at Login, `caff menu-bar start \| stop \| enable \| disable` |
| The `caffeinate2` group for standard accounts | Removed: the helper serves administrators only |
| `sleepdetect` | Removed (for sleep history, `pmset -g log`); delete `~/.cargo/bin/sleepdetect` |

## Uninstall

    caff helper uninstall                    # first, while caff is still installed
    caff menu-bar disable                    # if you used enable
    brew uninstall --cask caffeinate2-app
    brew uninstall caffeinate2               # or: cargo uninstall caffeinate2 caffeinate2-helper caffeinate2-tray
    rm -r ~/Library/Application\ Support/caffeinate2

Turn off Start at Login in the menu, and quit the menu bar app, before removing it. Neither
`brew uninstall` nor `cargo uninstall` removes the helper; the menu's **Uninstall Helper…** does
the same as `caff helper uninstall`. If it cannot turn sleep back on, it says so and exits 1; then
run `sudo pmset -a disablesleep 0`. The last line removes the settings file, session records and
the menu bar app's lock file.

## Development

    cargo build --locked -p caffeinate2 -p caffeinate2-helper
    cargo build --locked -p caffeinate2-tray
    cargo test --workspace --locked

Build the menu bar app in its own cargo invocation. One invocation unifies features, and the
tray's AppKit crates would link libobjc and Foundation into the other binaries:
`scripts/check-links.sh <bin dir>` checks the linked binaries and `scripts/check-deps.sh` the
dependency trees.

- **Dev instance.** Debug builds never touch the real helper, setting or settings: they default
  to a DEV instance in `/tmp/caffeinate2-dev-<uid>/`, or in the directory that
  `--instance-dir <DIR>` (on `caff`, `caffeinate2-tray` and `caffeinate2-helper`) or
  `CAFF_INSTANCE_DIR` names, which points a release build there too; the option wins over the
  variable. The drop-in `caffeinate2` takes only the variable, keeping its flags those of
  `/usr/bin/caffeinate`. `caffeinate2-helper` run there with no other arguments serves
  `helper.sock` and reads and writes fake `SleepDisabled`, power and thermal files under `fake/`
  (an empty `fake/unsupported` plays a macOS without the private setter); `caff helper install`
  exits 64; the settings file is `tray/config.toml`;
  `caff menu-bar enable` writes a plist under `LaunchAgents/` without telling launchd, and
  `caff menu-bar start` runs the debug `caffeinate2-tray` next to `caff` with the instance's
  directory; the menu bar app hides Start at Login and migrates nothing.
- **Benches** (`divan`): `cargo bench -p libcaff` (snapshot decode), `-p caffeinate2-core`
  (cold and warm attribution), `-p caffeinate2-sys` (the drop-in's fd cleanup) and
  `-p caffeinate2` (the drop-in's start-up, which takes millisecond-long idle assertions: quit the
  menu bar app first, as for the live tests).
- **Completions and man pages**: `cargo run -p xtask -- assets <dir>` writes `completions/`
  and `man/man1/` there, from caff's own definition.
- **The app**: `scripts/make-app.sh [bin dir] [out dir]` assembles and ad-hoc signs
  caffeinate2.app from built binaries; `scripts/package-release.sh` builds the release tarball.
- **Live tests** create real power assertions and run the drop-in against
  `/usr/bin/caffeinate`: `cargo test --workspace --locked -- --ignored --test-threads=1`. Quit
  the menu bar app first: App Watcher would turn their assertions into real Lid-Closed Mode
  holds.
- **Root test**: `CAFFEINATE2_ROOT_E2E=1 scripts/root-e2e.sh` (as yourself; it asks `sudo` for
  root) installs the real helper, changes the sleep setting and checks the 0.9 cleanup against a
  synthetic 0.9 install, then restores both. It needs no helper installed and no menu bar app
  running. Run it by hand only.

## Library

The IOKit power-assertion code is a separate crate, [libcaff](https://crates.io/crates/libcaff):
keep the Mac awake, list what else keeps it awake, and read whether sleep is turned off and the
lid closed. It never changes that setting.

## License

[MIT](LICENSE.txt).
