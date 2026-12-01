# ios-app-auto-refresher

Apps you sideload with a **free Apple ID** stop launching after 7 days. This tool keeps them alive: register each
app's source folder once, and it rebuilds or re-signs and reinstalls whatever is about to expire. It can do that from
a command, from a desktop app with a menu bar icon, or on its own in the background over Wi-Fi.

It works like Sideloadly, except that it builds from your source code and needs no clicking.

## Requirements

- **macOS with Xcode.** In Xcode → Settings → Accounts, sign in with your Apple ID. That creates the free "Personal
  Team" the apps are signed with.
- **An iPhone:**
  - paired with the Mac (connect it once and tap Trust);
  - with Developer Mode on (Settings → Privacy & Security);
  - for Wi-Fi refreshes, with "Connect via network" ticked in Xcode's Devices window.
- **Rust 1.89 or newer**, installed with [rustup](https://rustup.rs).
- **Your apps' own tools**, such as CocoaPods, Flutter, or Node and yarn/npm for Expo.

Building from source needs a Mac. Windows and Linux can re-sign and install `.ipa` files that a Mac exported (see
[Windows and Linux](#windows-and-linux)).

## Quick start

```sh
git clone <this repo> && cd ios-app-auto-refresher
make add                         # pick from the iOS projects in ~/Develop (SCAN=<folder> for another)
make add DIR=~/Projects/my-app   # or add one folder (NAME=... to rename it)
make refresh                     # build, sign and install whatever needs it
make schedule                    # background refresh: checks every 30 min, refreshes near expiry
make gui-install                 # desktop app in /Applications, with a menu bar icon
make autostart                   # start the menu bar app at login
make                             # list every target
```

`make` always uses rustup's toolchain, even when an older Homebrew `rustc` comes first on your `PATH`. Every target
runs `scripts/refresh.sh`, which builds the `refresher` binary on first use. You can call it directly:
`./scripts/refresh.sh status`. On Windows, use `scripts\refresh.ps1`.

Adding an app prints the build recipe it detected before saving. The desktop app does the same through **Add app…**,
or **Manage…** next to an app on the **On iPhone** tab.

## What a refresh does

For each enabled app the tool decides what's needed, from the source fingerprint and from when the installed
signature expires.

| Situation | Action |
|---|---|
| The installed build matches the source and has more than `refresh_before_days` left | **up to date**: skipped in about a second |
| The source is unchanged, but the signature expires soon | **re-sign**: an incremental `xcodebuild` with a fresh 7-day profile, then install |
| The source changed, there's no install yet, or you passed `--force` | **rebuild**: the prepare steps, then `xcodebuild`, then install |

1. **Preflight**
   - Checks the Xcode version.
   - Checks the phone: paired, Developer Mode on, reachable over USB or Wi-Fi. USB is preferred.
   - Reads your personal team from Xcode's account store.
2. **Prepare** (rebuild only)
   - Runs the app's own steps under `zsh`.
   - Applies the app's `.nvmrc` through nvm, and sources its env script.
   - Stops any step that runs longer than `step_timeout_minutes`.
3. **Build and sign**
   - Runs `xcodebuild -allowProvisioningUpdates -allowProvisioningDeviceRegistration` with automatic signing against
     your free team.
   - First moves any cached profile that's about to expire into `profile-backup/` (it's never deleted), so Xcode fetches a fresh one.
4. **Install**
   - Uses `xcrun devicectl device install app`, which upgrades the app in place.
   - **Never uninstalls**, because the phone holds the only copy of each app's data.
5. **Record**
   - Saves the new expiry and exports `artifacts/<app>.ipa`, plus a copy to `ipa_drop_dir` if that's set.
   - Writes a log to `logs/`, keeping the newest 50.

**One refresh at a time.** Every refresh holds an OS-level lock: from the CLI, the desktop app or the background job.
Anything else waits, and the build targets in `make` refuse to compile while an app is being built.

## Commands

```
refresher add [<dir|file.ipa>] [--name N] [--scan DIR] [--dry-run]
                                      register an app; without a path, scan a folder and pick
refresher list | remove N | enable N | disable N
refresher refresh [APP…] [--force] [--only-expiring] [--device UDID|name]
                  [--dry-run] [--no-install] [--launch] [--no-notify] [-v]
refresher refresh --background        what the scheduled job runs (see below)
refresher status [--check-device]     expiry countdown, source changed?, last run
refresher devices                     phones you can refresh (USB / Wi-Fi)
refresher doctor                      Xcode, team, certificate, phone, each app's tools, config warnings
refresher schedule install [--every 30m | --at HH:MM] | uninstall | status
refresher autostart [on|off|status]   start the menu bar app at login
refresher login [--email E] | logout  Apple ID for .ipa apps (Windows/Linux)
refresher config [path|show]
```

`--dry-run` prints the exact script for every step, with `env` values hidden. `--no-install` builds, signs and
exports the IPA without touching the phone.

## Background refresh

`make schedule` installs a background job: a launchd job on macOS, a systemd user timer on Linux, or a Windows
scheduled task. It runs `refresher refresh --background` every 30 minutes, and once at login.

- **When nothing is due:** each check only reads `state.json` and exits in milliseconds. It doesn't start Xcode, ask
  the phone anything, or write a log.
- **When an app is due:**
  - An app is due once it has fewer than `refresh_before_days` left on the phone it was last installed on.
  - The check re-signs and reinstalls it as soon as the phone is reachable.
  - Over a 1-day window, that's about 48 chances to find the phone on your network.
- **Which apps:** only apps the tool has already installed once. Run `make refresh` for a new app first.
- **What gets built:** a due app is built from its project folder as it is at that moment, uncommitted edits included.
- **Notifications:**
  - You get one after a refresh.
  - If an app can't be refreshed and has less than 12 hours left, you get a warning, at most once every 6 hours.
- **Sleep:** launchd skips checks while the Mac sleeps and runs one on wake.
- **Which `refresher` it runs:**
  - The job runs its own copy of the CLI, kept in the config folder, so `make clean` can't break it.
  - Run `make schedule` again after updating the tool. It refuses while a refresh is running.
- **Status and logs:** `make schedule-status` shows recent runs, and so does the desktop app's status card.

## Desktop app (macOS and Windows)

A native Rust app built with egui; there's no web view. It shares the CLI's config and state.

```sh
make gui            # run it (dev build)
make gui-install    # build "iOS App Refresher.app" and copy it to /Applications
make gui-build      # build the .app into target/release/bundle/
make win-build      # build the Windows .exe from this Mac into dist/ (needs cargo-xwin)
```

On Windows you can also build it with `scripts\build-app.ps1` (`-Zip` makes a zip file). To reach the phone, Windows
needs Apple Devices or iTunes installed.

- **Menu bar / tray icon.** Its menu shows:
  - the phone;
  - each app with ✓ / ⚠ / ✗ and its time left, with a submenu for **Refresh now**, **Rebuild from scratch** and
    **Show in app**;
  - **Refresh all apps** and the background status;
  - **Open**, **Start at login** and **Quit**.

  While anything refreshes, the icon spins, the menu names the app and step, and the refresh items are disabled. On
  macOS the icon shows a short title such as `⚠ 20h` when an app needs attention.
- **Tabs:**
  - **Apps:** a background-refresh status card, then one card per app with a 7-day expiry bar and actions.
  - **On iPhone:** the sideloaded apps on the phone. Use **Manage…** to add the source folder for one.
  - **Health:** the `doctor` checks.
  - **Settings:** refresh options and the background schedule.
- **Window:**
  - Closing the window keeps the app in the menu bar, with no Dock icon. **Quit** really quits.
  - Only one copy runs. Opening the app again brings up the running copy's window.
- **Start at login:**
  - Turn it on from the menu, Settings, or `make autostart`. The app then opens hidden in the menu bar.
  - It uses a LaunchAgent on macOS, the `HKCU\…\Run` registry key on Windows, and `~/.config/autostart` on Linux.
  - Turning it on also turns on the background refresh.

## Windows and Linux

Only a Mac can build iOS apps from source. Any OS can re-sign and install the `.ipa` files a Mac exports, using your
Apple ID, as Sideloadly does:

1. On the Mac, set `ipa_drop_dir` to a folder both machines can see, such as iCloud Drive, Dropbox or an SMB share.
2. On Windows/Linux, sign in once with `refresher login --email you@example.com`.
   - The password goes to the OS keychain.
   - Answering 2FA once lets later runs be unattended.
3. Register each exported IPA with `refresher add /path/to/drop/my-app.ipa`, then refresh as usual.

**Details:**
- **Bundle IDs stay the same,** so installs upgrade your existing app and keep its data. The tool reuses the App ID
  Xcode already registered.
- **Development certificates are never revoked.** A free account holds only a few, and one belongs to Xcode on your
  Mac. If none are free, the run stops and explains what to do.
- **The phone is reached through usbmuxd.**
  - On Windows that's Apple Devices or iTunes; on Linux, the `usbmuxd` package.
  - Wi-Fi works when the phone is set up for Wi-Fi sync.
- **IPA unpacking is hardened.** IPAs are unpacked into a private temp folder. Absolute paths, `..` and symlinks that
  point outside the folder are refused, and setuid bits are stripped.

## Config

`refresher config path` shows where the config lives. On macOS that's
`~/Library/Application Support/com.theprojects.ios-app-auto-refresher/config.toml`. Set `IOS_REFRESHER_HOME` to use
another folder.

```toml
[global]
team_id = "auto"                 # or your team ID
device = "auto"                  # or a UDID / device name
refresh_before_days = 2          # refresh once fewer than this many days remain
developer_dir = "/Applications/Xcode.app/Contents/Developer"
xcode_major = 27                 # pinned on the first `add`; 0 = don't check
extra_path = ["/opt/homebrew/bin", "/usr/local/bin", "~/.cargo/bin"]   # PATH for build steps
ipa_drop_dir = "~/Library/Mobile Documents/com~apple~CloudDocs/ios-ipas" # optional
notify = true
step_timeout_minutes = 90        # stop a hung build step; 0 = no limit
# anisette_url = "https://…"     # optional, for Apple ID sign-in (see Network & privacy)

[[apps]]
name = "my-app"
path = "/Users/me/Projects/my-app"
kind = "expo"                    # flutter | expo | native | ipa
workspace = "ios/MyApp.xcworkspace"   # omit to use ios/*.xcworkspace after prepare
scheme = "MyApp"
build_wrapper = "bash scripts/use-env.sh prod"   # optional prefix for xcodebuild
prepare = ["yarn install --frozen-lockfile", "npx expo prebuild --platform ios --clean"]
env = { EXPO_NO_GIT_STATUS = "1" }
```

- **Unknown or misspelled keys** are ignored but reported: `refresher` prints a warning, and `doctor` lists them.
- **App names** may contain letters, digits, `-`, `_` and `.`.
- **Environment:** `env` keys must be valid variable names. `env_script` must be a path inside the app folder.
- **Changing a recipe** triggers a rebuild.

**How each stack is detected:**
- **Flutter** (`pubspec.yaml`)
  - Runs `pod install`, then `flutter build ios --config-only --release`.
  - If `scripts/backend-env.sh` or `scripts/env.sh` exists, it's sourced, and the UPPER_CASE variables it sets are
    passed as `--dart-define`s.
- **Expo** (an Expo app config)
  - Installs with the lockfile's package manager, then runs the `prebuild:prod` script if there is one, otherwise
    `expo prebuild --clean`.
  - `scripts/with-xcode.sh` and `scripts/use-env.sh prod`, if present, wrap xcodebuild, because the JS bundle is
    built inside it.
- **Native:** a `.xcworkspace` or `.xcodeproj` at the top level or in `ios/`, with `pod install` when there's a Podfile.

## Network & privacy

- **No telemetry.** The tool talks to:
  - Apple, through Xcode's own signing on a Mac, or through Apple's developer services for `.ipa` apps;
  - your phone;
  - on the Apple ID path only, an **anisette** server. Apple's sign-in needs device-attestation data, and the default
    server (`ani.iloader.app`, run by a third party) provides it. Your Apple ID password goes to Apple, not to that
    server, but the server sees this machine's provisioning requests. Set `anisette_url` to use another `https://` server.
- **Where data is stored:**
  - Your config, state (device IDs, expiry dates), logs (full build output) and exported IPAs stay in the config
    folder, which is private to your user (`0700` on macOS/Linux).
  - The Apple ID password lives only in the OS keychain.

## Free Apple ID limits

- **Active apps:** 3 sideloaded apps per device. The tool warns if you enable more.
- **App IDs:** 10 new App IDs per 7 days. Refreshing never changes a bundle ID, so it uses no new App IDs.
- **Trusting the developer:** after the first install from your team, trust it on the phone under Settings → General →
  VPN & Device Management.
- **Copies from other tools:**
  - A copy installed by another tool under the same Apple ID upgrades in place.
  - A copy signed by a **different** team is refused, and the tool stops rather than deleting it.

## Troubleshooting

- **Run `refresher doctor` first.**
- **The background job:** `make schedule-status` shows recent runs, and the desktop app's status card shows the step
  in progress.
- **A full Expo/React Native rebuild** takes 5–15 minutes. Background runs use normal priority, so they aren't
  throttled.
- **Builds fail with `ENOTEMPTY`:** something, such as a Finder window on the project, keeps recreating `.DS_Store`
  files while a build deletes folders. The tool retries the build up to 3 times.
- **macOS 27 crash:**
  - AppKit's Touch Bar tracking can try to remove an observer it never added, and the uncaught `NSRangeException`
    aborts the app.
  - The app wraps that one method (`-[_NSTouchBarFinderObservation invalidate]`) and ignores only that exception.
  - `IOS_REFRESHER_SELFTEST_TOUCHBAR=1 ios-app-refresher` checks the guard; it should print `exceptions caught: 1`.
- **The app won't open after downloading it:** a downloaded build is only ad-hoc signed, so macOS Gatekeeper may block
  it. Build it yourself with `make gui-install`, or right-click → Open.

## Development

```
crates/core      refresher_core: config, detection, executor, fingerprints, build, devices, profiles,
                 state, lock, schedule, autostart, notifications, the refresh pipeline
crates/appleid   refresher_appleid: Apple ID sign-in, signing that keeps the bundle ID, usbmuxd install
crates/cli       the `refresher` binary, plus end-to-end tests
app/             the desktop app (egui/eframe, tray-icon): macOS .app and Windows .exe
scripts/         refresh.sh / refresh.ps1, bundle-macos.sh, build-app.ps1
```

```sh
make test    # all tests
make lint    # rustfmt check + clippy -D warnings
make fmt     # format (rustfmt.toml)
```

**Tests:**
- **Unit tests:** the decision logic, config and state compatibility, quoting, scheduler and autostart files, the
  lock, IPA unpacking, and more.
- **CLI end-to-end tests:** run the real binary against a temp config folder.
- **macOS-only end-to-end tests** (`crates/cli/tests/fake_toolchain.rs`):
  - They run full refreshes against fake `xcodebuild`/`xcrun` scripts and a fake device.
  - They never touch a real phone, Xcode account or config.

**CI** (`.github/workflows/ci.yml`) is sized for a small free-tier budget:
- **Every push to `main` and every PR:** a cached Linux job runs formatting, lint and tests.
- **Release tags and manual runs:** Windows builds and tests too.
- **macOS:** only on manual request.

**Debug-only hooks:** `IOS_REFRESHER_SCREENSHOT=<png>` (+ `_TAB=apps|phone|health|settings`) and
`IOS_REFRESHER_TRAY_SELFTEST=1` exist only in debug builds.

## Status

| Piece | State |
|---|---|
| macOS: build from source, sign, install over USB/Wi-Fi, skip unchanged, background refresh | working; used daily |
| Desktop app with menu bar icon and start at login (macOS) | working |
| Desktop app on Windows | builds and passes clippy; not yet run on Windows |
| Windows/Linux `.ipa` path (Apple ID via `isideload` + `idevice`) | built and unit-tested; not yet run with a real Apple ID |
| Linux CI job | written, but hasn't run yet |

## License

MIT, see [LICENSE](LICENSE).
