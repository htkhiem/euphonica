![Euphonica icon](data/icons/hicolor/scalable/apps/io.github.htkhiem.Euphonica.svg)
# Euphonica

[![Flathub Downloads](https://img.shields.io/flathub/downloads/io.github.htkhiem.Euphonica?style=flat-square&logo=flathub)](https://flathub.org/en/apps/io.github.htkhiem.Euphonica)

A library-oriented music player, with delusions of grandeur.

It exists to sate my need for something that's got the bling and the features to back that bling up.

## Features
- **Both a self-contained music player and an MPD-compatible client.** It does this by orchestrating its own MPD instance if needed. The power of MPD, without the hassle!
  - Plays FLAC, MP3, OGG, Opus, WavPack, MP4/AAC, MOD, Musepack, WAV and any other format supported by FFmpeg.
  - Plays DSD (DSF/DFF) directly if your hardware supports it, with DoP fallback if not.
  - Detailed GUI for configuring MPD. No more manual MPD config file editing.
  - Bit-perfect playback possible with the right output config and hardware chain (ALSA, zero resampling, no volume control, etc).
- Customisable spectrum visualiser, reading from MPD FIFO or system PipeWire.
- Adaptive GTK4+`libadwaita` UI exposing most MPD features, from queue reordering and ReplayGain to crossfade and MixRamp configuration.
- Practically **zero-cost** static background blur powered by [libblur](https://github.com/awxkee/libblur). Go ham with blur radius!
- Automatic accent colours based on album art.
- Advanced client-side dynamic playlists.
  - Both query-based and sticker-based filtering rules are supported together.
  - Multiple ordering clauses (or random shuffle on refresh).
  - Auto-refresh scheduling (hourly, daily, weekly, etc).
  - Optional fetch limit for things like top-10 playlists.
  - Graphical rules editor with live error checking.
  - Save a dynamic playlist's current state as an MPD-side static playlist whenver you want.
  - JSON import/export for sharing & backing up dynamic playlist rules.
- Fetch album arts, artist avatars and synced song lyrics from external sources (currently supports Last.fm, MusicBrainz, TheAudioDB and LRCLIB).
- myMPD-compatible stickers handling (now with new album stickers standard). Both album and song ratings are supported.
- Integrated MPRIS client & Flatpak-friendly run-in-background.
- Audio quality indicators (lossy, lossless, hi-res, DSD) for individual songs as well as albums & detailed format printout.
- Asynchronous search for large collections. The app as a whole should work with any library size (tested with up to 30K songs).
- Configurable multi-artist and multi-genre tag syntax parsing.
- Performant album art fetching & display (LRU-cached to both cut down on disk reads and RAM usage).
- Volume knob with dBFS readout support ('cuz why not?).
- `ncmpcpp`-inspired keyboard shortcuts.
- MPD passwords are securely stored in your user's login keyring.
- Commands are bundled into lists for efficient MPD-side processing where possible.

## Screenshots

The below were captured with a mix of dark and light modes.


- Album View[^1]
  <img width="2100" height="1500" alt="album-view" src="https://github.com/user-attachments/assets/655cbce3-47ae-44d3-897a-348db341ff9b" />

- Artist View[^1]
  <img width="2500" height="1780" alt="artist-view" src="https://github.com/user-attachments/assets/9b3e98da-0bba-4719-8e68-a70203710af4" />

- UI at different sizes[^1]
  <img width="4984" height="3560" alt="mini-ui" src="https://github.com/user-attachments/assets/a30845a3-2cdd-40e0-93a1-2383022a96ec" />

- Queue View[^1]
  <img width="2500" height="1780" alt="queue-view" src="https://github.com/user-attachments/assets/cfc760ef-5d94-48d5-b1b8-2f34c9b4bdd6" />

- Album wiki [^1][^2]
  <img width="2500" height="1780" alt="album-content-view" src="https://github.com/user-attachments/assets/39a3f7a6-2d59-48ba-9e7d-80e96db56b91" />

- Artist bio, with local edits
  <img width="2500" height="1780" alt="artist-content-view" src="https://github.com/user-attachments/assets/cfce80dc-88d4-4aef-8e6f-d86776ce5989" />

- Dynamic Playlist Editor[^1]
  <img width="2100" height="1500" alt="dyn-playlist-editor" src="https://github.com/user-attachments/assets/971b1c88-59d1-4750-a72b-6af56bc7aa9a" />

- Settings GUI for pretty much everything[^1]
  <img width="2100" height="1500" alt="viz-settings" src="https://github.com/user-attachments/assets/efc07616-e74a-4955-8f8b-da4c5762537d" />


[^1]: Actual album arts and artist images have been replaced with random pictures from [Pexels](https://www.pexels.com/) and other sources. All credits go to the original authors.
[^2]: Auto-fetched artist bios and album wikis are user-contributed and licensed by Last.fm under CC-BY-SA. Euphonica supports local editing and syncing between local instances but not sharing.

## Installation

The preferred way to install Euphonica is as a Flatpak app via Flathub:

<a href='https://flathub.org/apps/io.github.htkhiem.Euphonica'>
    <img width='240' alt='Get it on Flathub' src='https://flathub.org/api/badge?locale=en'/>
</a>

The Flatpak installation bundles MPD 0.24 internally to power Standalone Mode.

Other ways to install Euphonica are listed below:

<details>
  <summary><h3>Arch Linux</h3></summary>

  **Full installation, latest commit**

  We have an official AUR `-git` package: [euphonica-git](https://aur.archlinux.org/packages/euphonica-git).

  **Full installation, version-pinned:**

  There is also a [version-pinned package](https://aur.archlinux.org/packages/euphonica) should `-git` is too bleeding-edge, kindly maintained by `supermario`.

  **Client-only, latest commit:**

  Starting from v0.98 the above includes `mpd` as a hard dependency. Should that be undesirable (for example if you only intend to use Euphonica as a client to an existing server, or have a non-standard MPD installation such as a fork), there's [euphonica-client-git](https://aur.archlinux.org/packages/euphonica-client-git).

  The app itself is the same, with Standalone Mode still available and can be pointed to your MPD executable.

  ```bash
  # Use your favourite AUR helper here
  paru -S euphonica-git
  ```

</details>

<details>
  <summary><h3>Nixpkgs</h3></summary>

  The Nix package is kindly maintained [here](https://search.nixos.org/packages?channel=unstable&show=euphonica&from=0&size=50&sort=relevance&type=packages) by [@paperdigits](https://github.com/paperdigits), [@aaravrav](https://github.com/aaravrav) and [@doronbehar](https://github.com/doronbehar).
</details>

## Set-up

Euphonica now comes batteries-included, with an onboarding guide to help you set things up.

For using Euphonica as a traditional MPD client, please see the [wiki article](https://github.com/htkhiem/euphonica/wiki/Installation-&-basic-local-configuration) for instructions on setting up a basic local instance.

## Build

<details>
  <summary><h3>Flatpak</h3></summary>

  Euphonica can also be built from source using `flatpak-builder`.

  This builds and installs Euphonica as a sandboxed Flatpak app on your system, complete with an entry in
  Flatpak-aware app stores (like GNOME Software, KDE Discover, etc). It should also work on virtually any
  distribution, and does not require root privileges. Unlike installing from Flathub, this always builds
  the **latest** commit and as such is more suitable for development and testing purposes. Also, it might
  **overwrite** the existing Flathub-distributed installation in case you have one.

  1. Add the Flathub repo in case you haven't already:

  ```bash
  flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
  ```
  2. Run `flatpak-builder` as follows:

  ```bash
  cd /path/to/where/you/cloned/euphonica
  flatpak-builder --force-clean --user --install-deps-from=flathub --repo=repo --install build-flatpak io.github.htkhiem.Euphonica-dev.json
  ```
  3. Once the above has completed, you can run Euphonica using:

  ```bash
  flatpak run io.github.htkhiem.Euphonica
  ```


  A desktop icon entry should also have been installed for you, although it might take a reboot to show up.

</details>

<details>
  <summary><h3>Meson</h3></summary>

  This builds Euphonica against system library packages, then installs it directly into `/usr/local/bin`.
  It is the most lightweight option, but has only been tested on Arch Linux.

  1. Make sure you have these dependencies installed beforehand:
    - `gtk4` >= 4.18
    - `libadwaita` >= 1.7
    - `meson` >= 1.5
    - `gettext` >= 0.23
    - `mpd` >= 0.24 (Euphonica relies on the new filter syntax and expanded tagging)
    - `sqlite` (metadata store dependency)
    - An `xdg-desktop-portal` provider
    - The latest stable Rust toolchain. I highly recommend using `rustup` to manage them. Using it, you can install the latest stable toolchain using `rustup default stable` or update your existing one with `rustup update`. Ensure that `rustc` and `cargo` are of at least version `1.88.0`.

      If you are on Arch Linux, `gettext` should have been installed as part of the `base-devel` metapackage, which also includes `git` (to clone this repo :) ).

  2. Init build folder

  ```bash
  cd /path/to/where/to/clone/euphonica
  git clone https://github.com/htkhiem/euphonica.git
  cd euphonica
  git submodule update --init
  ```

  3. Set up build folder:

  ```bash
  # Release mode enables compiler optimisations & strips debug symbols.
  # Will take significantly longer to build.
  meson setup build --buildtype=release -Dprofile=default --reconfigure

  # Dev mode: willbuild with debug symbols + skip optimisations
  # for quicker builds. Birb also gets a hard hat :)
  meson setup build --buildtype=debug -Dprofile=dev --reconfigure
  ```

  4. Compile & install (will require root privileges)

  ```bash
  cd build
  meson install
  ```
</details>

## TODO
- For v1.0, think of a new UI to cleanly resolve the following issues:
  - Recent View not being very useful.
  - **More browser-like navigation between pages, with actual navigation history instead of leading back to the outermost view**.
  - A "Tracks" view that displays the library track by track, with advanced sorting & filtering.
  - Advanced filtering and sorting in Albums, Artists and Tracks View.
- Local socket-exclusive features:
  - Library management operations such as tag editing (will require access to the files themselves)
  - Save downloaded album arts and artist avatars directly into the music folders themselves so other instances
    and clients can use them.
