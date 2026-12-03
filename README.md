# Louder

**Turn any Windows app up past 100%. No driver, no virtual cable.**

A video is too quiet and the app's slider is already at the top. Louder makes that one app louder, up to 400%, and leaves the rest of your sound alone.

## Get it

Download `louder.exe` from the [releases page](https://github.com/adhammomen/louder/releases) and run it. There is nothing to install. Windows 11, 64-bit. Windows 10 has not been tried.

The file is not signed yet, so Windows may warn that it comes from an unknown publisher. Choose **More info**, then **Run anyway**. Each release lists the file's SHA-256, so you can check you have the same file.

Close the window and Louder stays beside the clock. Right-click its icon to open it, to start it with Windows, to fix your sound, or to quit.

## What it does

- **Boosts one app**, from 0% to 400%. Other apps are not touched.
- **Limits the peaks**, so a boost gets louder without clipping.
- **Evens out loud and quiet** in one app, if you want it.
- **Five-band equaliser** per app.
- **Remembers** the setting for each app.

## What to know first

- **A boosted app plays about 44 ms later.** You will not notice it in films, music or talk. In rhythm games and competitive games you may. Apps you do not boost are not delayed.
- **Calls cannot be boosted.** Windows hides sound that an app marks as a call or game chat from every other program. Louder leaves it alone.
- **Apps that take the sound device for themselves** (exclusive mode) are left alone too.
- **Louder can be loud.** Start low, and take care with headphones.

## How it works

Windows lets a program listen to one other app. Louder turns the app down to 1% (-40 dB), listens to it, makes what it hears louder, and plays that instead. The faint original is about 46 dB below the boosted sound at 200%.

Windows hands the sound over in blocks of 10 ms on two clocks that drift against each other. Louder chooses the moment its tap opens so that each block arrives just in time, replaces the tap when it drifts, and steers by less than half a cent of pitch.

## If something goes wrong

Turning an app down is the dangerous part: a program that crashes could leave it quiet. So before Louder touches a volume it writes down the old one, and a second small process puts everything back if the first one dies. In the tests Louder was killed while boosting 10 times; the volume was back within 19 ms each time.

If an app ever stays quiet, press **Fix my sound**, or run `louder.exe fix`.

## What has been tested

On one laptop, Windows 11, Realtek speakers:

| Test | Result |
|---|---|
| Four hours on Chrome, 14 tap changes | 0 clicks, 0 dropouts |
| Every processor core busy, 2 minutes | 0 clicks |
| Boost exact at 100, 200, 400 and 800% | yes |
| Delay added | 43.7 ms, up to 45 ms while starting |
| Late start (about 1 in 15) | 10 ms more at first, gone within 45 s |
| App closed while boosted, 25 times | volume right every time |
| Processor, in the tray, boosting | 5 to 10% of one core |

Worked with: Chrome, Edge, Firefox, VLC.
Not tested yet: Bluetooth, USB sound cards, Discord, Spotify, games.

## Build it

Louder is written in Rust and builds with the `x86_64-pc-windows-gnu` toolchain. `windres` from MinGW gives the program its icon; without it the build still works, without the icon.

```
cargo build --release --bin louder
```

The `suite` program in `src/bin` is the test bench behind the numbers above.

## Licence

GPL-3.0-or-later. See [LICENSE](LICENSE).
