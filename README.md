<p align="center"><img src="design/icon.png" width="112" alt=""></p>

# Bunkatsu 分割

**Split big Switch files so they fit on a FAT32 SD card.** Pick a `.nsp`, `.xci` or `.nsz`, pick
your SD card, press *Split it*. Bunkatsu writes the split-folder layout that the Switch reads as
one file, sets the archive bit for you, and checks every byte afterwards.

Runs on Windows, macOS and Linux.

![Bunkatsu](docs/screenshot.png)

## What it does

- **Any file, from anywhere.** Choose it with the file picker, or drop it on the window.
- **Any destination.** SD cards and USB drives show up by themselves as you plug them in, with their
  format (FAT32, exFAT…) and free space. Click one to write straight to it, or choose any folder.
- **The Switch split layout.** `Game.nsp` becomes a *folder* called `Game.nsp` holding parts
  `00`, `01`, `02`… of 4 GiB − 64 KiB (`0xFFFF0000` bytes) each. Atmosphère, DBI, Tinfoil and
  the other installers read that folder as the original file.
- **Several files at once.** Choose or drop a game, its update and its DLC together (or more games):
  they go in a queue, a game before its update, an update before its DLC, and *Do all* splits or
  copies them one after another. Each row says what will happen to it, then how it went.
- **Straight from an archive.** Drop a `.rar`, `.zip` or `.7z` (or any part of one: `.part1.rar`,
  `.r00`, `.7z.001`…). Bunkatsu lists what's inside, unpacks only the game files (`.nsp`, `.xci`,
  `.nsz`, `.xcz`, `.nup`) into a folder next to the archive, and puts them in the queue. Once they're
  safely on the card it deletes that folder, unless you tick *Keep the unpacked files*; the archive
  itself is never touched. It asks for a password when the archive has one, says which part is
  missing when one isn't there, and stops on a damaged archive instead of putting a damaged game on
  the card (all three formats carry a checksum of every file). It needs free space next to the
  archive for the game files, and checks that first.
- **Your own dumps (exefs + romfs).** Drop a game dumped as folders (`exefs/` with `main` and
  `main.npdm`, and `romfs/`, even inside a version folder such as `131072/`). Bunkatsu reads its
  title id from `main.npdm`, names it from the game list, and writes it to the card as an nx2-flow
  game folder, `games/<Name> [<title id>]/`, then adds its cover. Two ways:
  - **Pack into romfs.bin** (the default): the `romfs/` folder is packed on the computer into one
    standard RomFS image, then written like any big file, in checked parts of 4 GB
    (`romfs.bin/00, 01…`). nx2-flow serves a `romfs.bin` whole, which a game of many thousands of
    files needs to start with all of them. The image is deleted afterwards unless you keep it
    (kept, writing the game to another card skips the packing). nx2-flow notes that it hasn't
    tried `romfs.bin` in parts on a FAT32 card yet.
  - **Copy the romfs folder as it is**: every file written and checked one by one. No image to
    build, but far slower for a big game, and it can't hold a file of 4 GB or more on FAT32.

  The RomFS builder makes byte-for-byte the same image as Atmosphère's own tool for the same files.
- **Small files too.** A file under 4 GB goes on the card as it is, in one piece: *Copy it* copies
  it with the same read-back check, and checks or repairs a copy that's already there.
- **Archive bit set automatically** when the destination is a FAT32 drive, on all three systems.
- **Checked part by part.** Each part is read back from the card right after it is written and
  compared with that part of the original (SHA-256). A part that comes back different is written
  again by itself, so a flaky reader costs one part, not the whole game. On Linux the check reads
  the card itself, not memory. *Skip checks* stops checking without stopping the copy.
- **Carries on after a failure.** If the reader drops out, the app is closed or the computer kills
  it, the finished parts stay on the card. Run it again with the same file and card and it picks
  up where it stopped. Its notes live on your computer, never on the card.
- **Repairs a copy.** Point it at a card that already has this game split: it checks every part
  and rewrites only the missing or damaged ones.
- **Honest progress.** It writes to the card steadily instead of filling the computer's memory
  first, so the bar shows the card's real speed, and it tells you when the card or reader is slow.
- **Knows the game.** It reads the title ID from the file name or from inside the NSP, and shows the
  game's real name, icon and whether it's the base game, an update or DLC. Names and icons come from
  [titledb](https://github.com/blawar/titledb), the open game list Tinfoil uses. It is downloaded once
  (about 86 MB) and kept as a small index.
- **Covers for nx2-flow.** When the card has [nx2-flow](https://github.com/Olmectron/nx2-flow) on it,
  Bunkatsu can save the game's icon as `/nx2-flow/covers/<title id>.jpg`, so the shelf shows it. It
  never replaces a cover that's already there. If you picked the card's root, it offers to save the
  parts in `nx2-flow/games`, the only place nx2-flow looks. nx2-flow reads the split folder as one
  game, and it doesn't need the archive bit.
- **Updates and DLC on an nx2-flow card.** An update goes in `nx2-flow/games` beside its game's NSP,
  which nx2-flow lays it over when it unpacks the game; Bunkatsu looks for that NSP on the card and
  says when it's missing, or when the game is there as a NUP or a folder instead (nx2-flow then
  won't use the update). A DLC file on its own is refused for an nx2-flow card: nx2-flow only gives
  DLC to a game from inside a `.nup`. Other cards (DBI, Tinfoil…) take updates and DLC anywhere.
- **Real box art (optional).** Add your own free key for any of these in *Settings → Box art*, and
  step 3 shows covers from each to choose from, with the eShop icon as the fallback:
  - **IGDB**: official covers. Create an app in the [Twitch developer console](https://dev.twitch.tv/console/apps)
    and copy its Client ID and Secret.
  - **SteamGridDB**: fan-made 600×900 covers. Get an API key from your
    [SteamGridDB preferences](https://www.steamgriddb.com/profile/preferences/api).
  - **ScreenScraper**: box fronts **and full box wraps** (saved to `covers/full/`). This needs your login
    and a developer ID, which you request on the ScreenScraper forum.

  Keys are saved only in Bunkatsu's own settings file on your computer, readable by your user alone.
- **Covers without splitting.** Choose a game that's already split (its folder of parts) or a file
  that fits whole, and use *Save cover*. **Covers for the whole card** scans `nx2-flow/games`,
  recognises every game (including parts cut by other tools, and the folders nx2-flow makes), and
  saves the missing covers in one go. You can click a picture to see the other covers found.
- **Safe.** It never touches anything that isn't a copy of the same file, checks free space first,
  and removes a half-written part if you cancel (the finished ones are kept for next time).

## Download

Get the installer for your system from the [Releases](../../releases) page:

| System | File |
|---|---|
| Windows 10/11 | `Bunkatsu_x.y.z_x64-setup.exe` (or the `.msi`) |
| macOS, Apple Silicon | `Bunkatsu_x.y.z_aarch64.dmg` |
| macOS, Intel | `Bunkatsu_x.y.z_x64.dmg` |
| Linux | `.AppImage` (runs anywhere), `.deb` or `.rpm` |

The builds are not code-signed yet, so the first launch needs one extra click:

- **Windows:** SmartScreen says "Windows protected your PC" → *More info* → *Run anyway*.
- **macOS:** right-click the app → *Open* → *Open*. If macOS says it is damaged, run
  `xattr -dr com.apple.quarantine /Applications/Bunkatsu.app` once.
- **Linux AppImage:** `chmod +x Bunkatsu_*.AppImage`, then run it.

## Using it

1. **File to split or copy.** *Choose file…* or drop the file on the window. Files under 4 GB don't
   need splitting: Bunkatsu copies them whole instead.
2. **Save to.** Click your SD card under *Drives found*, or *Choose folder…* for a subfolder or any
   other place.
3. **Split it.** Leave *Check every part after writing* on unless you are in a hurry.

When it's done, put the card in the Switch and install the folder like any `.nsp`.

### If the archive bit couldn't be set

The bit belongs to the FAT32 card, so it can only be set when Bunkatsu writes **directly to the
card**. If you split to your computer's drive and copy the folder over afterwards, set the bit on
the console: in **Hekate**, *Tools → Arch bit · RCM · Touch · Partitions → Fix Archive bit*.

## Build from source

You need [Rust](https://rustup.rs), Node.js 20+, and the
[Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your system.

```bash
npm install
npm run dev        # run it
npm run build      # installers end up in src-tauri/target/release/bundle/
cargo test --manifest-path src-tauri/Cargo.toml
```

The UI is plain HTML/CSS/JS in `src/`. After editing `src/index.template.html` or
`src/icons.svg`, run `python3 build-html.py`, which puts the icons into `src/index.html`.

An end-to-end test on a real FAT32 volume (it writes a multi-part split, verifies it and checks
the archive bit):

```bash
BUNKATSU_SRC=/path/to/big.nsp BUNKATSU_FAT_DIR=/media/you/SDCARD \
  cargo test --release --manifest-path src-tauri/Cargo.toml -- --ignored --nocapture
```

Tests on real archives (7z and ZIP made with the installed `7z`; RAR made with `rar` when it is
installed, and otherwise checked on the sample RARs that ship with the unrar crate):

```bash
cargo test --manifest-path src-tauri/Cargo.toml real_archives -- --ignored --nocapture
```

Releases: push a tag such as `v0.1.0`, and GitHub Actions builds every installer and attaches
them to a draft release.

## Credits

RAR archives are opened with RARLAB's UnRAR source code (through the
[unrar](https://crates.io/crates/unrar) crate), whose freeware license allows using it to unpack
RAR archives but not to recreate the RAR compression; see the
[UnRAR license](https://www.rarlab.com/license.htm). ZIP and 7z are read with the
[zip](https://crates.io/crates/zip) and [sevenz-rust2](https://crates.io/crates/sevenz-rust2)
crates (MIT/Apache-2.0).

The design is *Dashi Pop*. The fonts are Bricolage Grotesque, Zen Maru Gothic and Martian Mono
(SIL Open Font License), bundled so the app works offline. The icons are drawn after
[Lucide](https://lucide.dev) (ISC).

MIT © 2026 TheOcarinaGuy
