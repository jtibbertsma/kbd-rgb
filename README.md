# kbd-rgb

RGB keyboard control for System76 laptops: set colors and effects from the command line or with
Menu-key combos, and get indicators for caps lock, num lock and scroll lock.

It's written for, and only tested on, the Serval WS serw14. `/sys/class/dmi/id/product_version`
contains your laptop's model. The serw14's keyboard has four lighting zones (left, center, right, and
the numpad), which blend into each other. Other System76 laptops that use the `system76` driver have
the same color files and may work, but they haven't been tested. Their keyboards may have fewer zones,
and the Menu combos match keys to zones by where they are on the serw14.

**Heads up:** the daemon takes over the built-in keyboard and passes your keys on through a virtual
keyboard. Other programs that read or grab the built-in keyboard (key remappers, hotkey tools) get
nothing from it, and keyboard-specific features like touchpad disable-while-typing may stop applying.
See [Using it with other input tools](#using-it-with-other-input-tools).

## Install

Requirements: System76's `system76` driver (from `system76-dkms`) with a 4-zone RGB keyboard, Rust 1.91
or newer (`cargo`, to build it), `zenity` (for the color dialog), and systemd.

```sh
git clone https://github.com/jtibbertsma/kbd-rgb.git
cd kbd-rgb
make
sudo make install
```

`make` builds the daemon and the `kbdrgb` command. `sudo make install` installs them, a udev rule that
lets your user write the keyboard's colors, and a [settings file](#settings), and starts the daemon as
the `kbd-rgb` systemd service. The service doesn't start at boot until you enable it, so if anything
goes wrong a reboot undoes it. Once it's working:

```sh
sudo systemctl enable kbd-rgb
```

Run `make && sudo make install` again after changing the code. `sudo make install` never builds, and it
stops if the binaries are older than the code.

**If the built-in keyboard stops responding**, reboot if you haven't enabled the service yet. Otherwise,
run `sudo systemctl stop kbd-rgb` from an external USB keyboard (the daemon only takes over the built-in
one), the desktop's on-screen keyboard, or SSH. Stopping the daemon hands the keyboard straight back.

## Command line

```sh
kbdrgb color 1E90FF                        # all zones one color
kbdrgb color FF0000 -z left -t 2           # fade the left zone to red over 2 seconds
kbdrgb zones FF0000 00FF00 0000FF FF00FF   # left, center, right, numpad
kbdrgb cycle AA00AA 00FF00                 # fade between 2 to 16 colors, over and over
kbdrgb rainbow -t 0.3                      # hues flowing across the zones, twice as fast
kbdrgb pulse 00FFFF -z extra -d 10         # breathe the numpad for 10 seconds
kbdrgb pulse 00FFFF -t 1.5 -e ease-in-out  # breathe slowly, easing in and out
kbdrgb brightness 128                      # 0-255, whole keyboard
kbdrgb mix FF0000 0000FF 0.25              # print the color a quarter of the way from red to blue
kbdrgb status                              # each zone's color or effect (the default)
```

| Option | Meaning | Commands |
|---|---|---|
| `-z`, `--zone ZONE` | `left`, `center`, `right`, `extra` (numpad), or `all` (the default) | `color`, `cycle`, `rainbow`, `pulse` |
| `-t`, `--time SECONDS` | seconds to fade from one color to the next | `color` (default 0, which sets it at once), `zones`, `cycle` (1), `rainbow` (0.6), `pulse` (0.5) |
| `-d`, `--for SECONDS` | stop after this long, keeping the color it stopped on | `cycle`, `rainbow`, `pulse` |
| `-e`, `--ease EASE` | how each fade speeds up and slows down (see [Easing](#easing)) | `color` (with `-t`), `zones`, `cycle`, `rainbow`, `pulse`, `mix` |

Effects keep going, even after a reboot, until their zone gets a new color. Each zone has its own effect
and time. Effects with the same colors and `--time` stay in step, however far apart you start them.

`zones` reads each zone's color or effect the same way as the [color dialog](#color-dialog), with commas
or quoted spaces between the words. `-t` and `-e` apply to the zones that don't have their own time or
curve, and `-e` skips plain colors that are set at once. Zones left out are white:

```sh
kbdrgb zones FF0000,0000FF 0000FF,FF0000 pulse,00FF00 rainbow   # an effect for each zone
kbdrgb zones "FF0000 0000FF 3 ease-in" 0000FF,FF0000,0.5        # each with its own time and curve
```

`status` prints each zone's color or effect the same way, including how long a timed effect has left. It
ends with a `kbdrgb zones` command that sets them all again, so you can keep a combination you like.

The driver also gives the light bar on the back of the laptop the color of the zone that was written
last. The daemon picks one zone for the light bar to follow, and writes that zone last. While anything
is fading, it's the most central zone with an effect, or the most central fading zone if no zone has an
effect. While nothing is fading, it's the most central zone that the last change set. From the most
central, the order is center, right, left, numpad. While a lock key is on, the daemon picks the zone the
same way, but the lock indicator's setting of a zone replaces the zone's own setting.

`mix` prints the color that a fade from the first color to the second color has after a fraction of its
time, from 0 to 1. The default is 0.5. It doesn't change the keyboard. You can set the fade's
[easing curve](#easing) with `-e` or on the second color, like `kbdrgb mix FF0000 0000FF:ease-in 0.25`.

Without the daemon running, `kbdrgb` can only set plain colors, set the brightness, print the colors, and
mix colors.

### Easing

By default each fade moves at a steady pace. An easing curve changes that, as in CSS: `ease-in` starts
slow and speeds up, `ease-out` starts fast and slows down, `ease-in-out` does both, `ease` is a gentle
`ease-in-out`, and `linear` is the default. For your own curve, give a cubic bezier's two control points
as `X1,Y1,X2,Y2`, each from 0 to 1, like `0.4,0,0.2,1` ([cubic-bezier.com](https://cubic-bezier.com)
draws them). A fading zone gets a new color at most 10 times a second (see the `frame`
[setting](#settings)), so curves are easiest to see on fades of a second or more.

`--ease` sets the curve for every fade. `COLOR:CURVE` sets the curve for fading into that one color, and
works with `color`, `cycle`, `zones`, and the second color of `mix`:

```sh
# ease into yellow, snap into blue, then back to red at a steady pace
kbdrgb cycle FF0000 FFFF00:ease-in 0000FF:0.9,0,0.1,1 -t 2
```

## Keyboard controls

Hold **Menu** (the key between right Alt and right Ctrl) and:

| Press | Effect |
|---|---|
| Any letter, symbol (except **-** and **=**), F-key, or numpad key | Select that key's zone |
| **Space** | Select the whole keyboard |
| **0–9** (top row) | Set the selected zone's [color](#palette). With nothing selected, colors the whole keyboard |
| **0–9** while still holding the zone key | Build a cycle through those colors |
| **=** | Make the selected zone's effect faster. With nothing selected, changes every effect |
| **-** | Make the selected zone's effect slower. With nothing selected, changes every effect |
| The same key twice | Open the [color dialog](#color-dialog) for that zone. Space twice opens it for the whole keyboard |
| **Backspace** | Undo |
| **Shift + Backspace** | Redo |

The zone stays selected while you hold Menu, so you can try several colors in a row. Tapping Menu on its
own still opens the context menu.

**Cycles:** keep holding the zone key and press two or more numbers, then let go of the zone key. For
example, Menu + hold **Q** + **1**, **3**, **7**, then let go of **Q**: the left zone cycles red,
yellow, blue. Each color lasts one second, unless you change the `[cycle]` [setting](#settings).

**Speed:** while you still hold Menu, press **=** to make the effect faster or **-** to make it slower.
Each press changes the time per color by a factor of 1.25, from 0.1 to 60 seconds. This also works on
rainbows, pulses, and effects that you started earlier: hold Menu, press a key in the zone, then press
**=** or **-**.

**Undo** goes back through the last 100 changes, from Menu combos, the dialog, or `kbdrgb`. Everything
in one hold of Menu is one change, and so is one `kbdrgb` command. A timed effect (`--for`) is never
brought back. Its zone goes back to what it was set to before. Redo works until you make a new change. You
can still undo and redo earlier changes after a reboot.

**Caps lock:** while it's on, the left zone stays red with a quick flash of white and the other zones
are white. Your colors and effects come back when you turn it off. Num lock and scroll lock have no
indicator unless you set one. The `[locks]` settings change all three indicators (see
[Settings](#settings)).

### Color dialog

Hold Menu and press a zone's key twice to type any color or effect. The dialog lists the palette, and its
entry box starts with the zone's current color or effect. Enter applies it, and Escape leaves the zone as
it was. Separate words with
spaces or commas, and put a time in seconds at the end:

| Type | Effect |
|---|---|
| `FF8800` | Set the color at once |
| `FF8800 2` | Fade to it over 2 seconds |
| `FF0000 0000FF 3` | Cycle through 2 to 16 colors, 3 seconds per color (default 1) |
| `rainbow 0.3` | Rainbow, 0.3 seconds per hue (default 0.6) |
| `pulse 00FFAA 1.5` | Fade between the color and a dim copy of it (default 0.5 seconds each way) |
| `FF0000 0000FF 2 ease-in-out` | Any of these with an [easing curve](#easing) |
| `FF0000 FFFF00:ease-in 0000FF` | A curve for fading into one color |

A cycle can also start with the word `cycle`, like `cycle FF0000 0000FF`. A curve on its own can go
anywhere, and it applies to every color. If you type more than one, the last one is used.

### Palette

| # | Color | # | Color |
|---|---|---|---|
| 0 | white `FFFFFF` | 5 | teal `00FFAA` |
| 1 | red `FF0000` | 6 | sky blue `0088FF` |
| 2 | orange `FF6600` | 7 | blue `0000FF` |
| 3 | yellow `FFFF00` | 8 | purple `8800FF` |
| 4 | green `00FF00` | 9 | pink `FF00AA` |

## Settings

The daemon reads its settings from `/etc/kbd-rgb/config.toml` when it starts. `sudo make install` puts
a file there that lists every setting with its default, commented out. To change a setting, remove the
`#` in front of it, edit its value, and restart the daemon:

```sh
sudoedit /etc/kbd-rgb/config.toml
sudo systemctl restart kbd-rgb
```

For example, these lines change the key to hold and the lock indicators:

```toml
mod-key = "RIGHTMETA"

[locks]
caps = "FF0000 0000FF 0.5; FFFFFF; FFFFFF; pulse FF0000"
num = "; ; ; 00FF00"
```

`caps`, `num` and `scroll` have a color or effect for each zone in the syntax of the
[color dialog](#color-dialog). A semicolon separates the zones, in the order left, center, right,
numpad. A zone that is left out or empty keeps its own color or effect, so `""` turns an indicator off.
In a zone that several indicators set, caps lock has priority over num lock, and num lock has priority
over scroll lock. An effect starts from its first color when
its lock turns on. A plain color can't have a time or a curve, because the indicator has no color to
fade from.

Installing again never replaces your file. The settings include:

- `[palette]`: the colors for 0–9, and their names in the color dialog
- `[locks]`: the caps lock, num lock and scroll lock indicators
- `undo-depth`: how many changes undo goes back through
- `[cycle]`, `[rainbow]`, `[pulse]`: the effects' defaults
- `frame`, `visible-step`: how often a fading zone gets a new color, and how much the color has to
  change before it's written again. Smoother fades cost more CPU.
- `mod-key`: the key to hold for the combos (default `COMPOSE`, the Menu key)
- `device`: the keyboard to grab (see below)

The file itself explains each one. To check it before you restart the daemon:

```sh
/usr/local/lib/kbd-rgb/kbd-rgb-daemon --check
```

This prints what is wrong and on which line. A daemon that is started with a file that doesn't work
exits, `journalctl -u kbd-rgb` has the reason, and you get a desktop notification after a few failed
starts.

### Using it with other input tools

To use another tool that reads or grabs keyboard input, such as a key remapper, either point it at the
virtual keyboard named `kbd-rgb virtual keyboard`, or let it grab the built-in keyboard and point the
daemon at the tool's virtual keyboard, with the `device` setting:

```toml
device = "keyd virtual keyboard"
```

`device` is a device name (from `/proc/bus/input/devices`) or a `/dev/input/...` path. If the device
isn't there, the daemon keeps retrying, and you get a desktop notification after a few failed starts.
`journalctl -u kbd-rgb` has the details.

### Sleep

The daemon gives the keyboard back just before the system sleeps, so that Alt+SysRq works if a suspend
hangs. It grabs the keyboard again after the system wakes up, once no key is down. Until then, typing
works and the Menu combos don't. This relies on systemd's logind, so it doesn't happen when something
suspends the system without logind, such as writing to `/sys/power/state`.

## Tests

```sh
cargo test
cargo clippy --all-targets
```

The tests use fake input devices and LED files, so they don't need root or the hardware. They need the
`dbus-daemon` program, which they use to run a private D-Bus with a fake logind on it. One more test
creates a real virtual keyboard for a moment, which sends no keys. It needs access to `/dev/uinput`,
and it only runs when asked for:

```sh
cargo test -- --ignored
```

To run the formatting check, clippy and the tests before every commit, enable the pre-commit hook:

```sh
make hooks
```

If a check fails, the commit is stopped. `git commit --no-verify` skips the checks.

## Uninstall

```sh
sudo make uninstall
```

This stops the daemon and removes everything `sudo make install` added, including the settings file and
the saved colors. The keyboard keeps its current colors.

## License

MIT. See [LICENSE](LICENSE).
