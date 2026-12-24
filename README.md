<p align="center">
  <img alt="Leonida News" src="assets/banner.png" />
</p>

<h1 align="center">Leonida News</h1>

<p align="center">
  A GTA VI mod that puts your police chases in the news on your in-game phone (build <code>1.0.2.1</code>).
</p>

<p align="center">
  <a href="https://audacity6io.github.io/Audacity-6-Docs/"><img src="https://img.shields.io/badge/Docs-Live%20Site-C66381?style=flat-square" alt="Live Documentation"></a>
  <a href="https://github.com/Audacity6L/Audacity-6-Modloader"><img src="https://img.shields.io/badge/Modloader-Audacity6-38BDF8?style=flat-square" alt="Audacity6 Modloader"></a>
  <a href="https://github.com/Audacity6L/Audacity-6-Launcher-Built"><img src="https://img.shields.io/badge/Launcher-Audacity6-D9A3AE?style=flat-square" alt="Audacity6 Launcher"></a>
  <a href="https://discord.gg/USJFxrpCM4"><img src="https://img.shields.io/badge/Discord-Join%20Community-5865F2?style=flat-square" alt="Discord"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-34D399?style=flat-square" alt="GPL-3.0-or-later"></a>
</p>

---

**Leonida News is a single-player mod for GTA VI on PC that makes the news react to what you do.** Normally the News app on your in-game phone ignores your crimes. With this mod, a police chase, a shootout or an unsolved killing ends up in the news: a short while later you can open the app and read an article about it, with a photo taken at the scene.

**How it works in the game:**

1. You get into trouble with the police.
2. During the chase the mod takes photos, for example from a police bodycam, a helicopter or a security camera.
3. You get away, get arrested or die.
4. About 15 to 30 seconds later the article is in the News app. It mentions what really happened, such as the street, the car you drove, the shots fired or the time.

No police after you? If somebody was killed, the news still reports it about a minute later, as a case without a suspect.

It uses the game's own News app: no overlay and no replacement phone.

**What you get:**

- **One article per chase**, once you got away, were arrested or died.
- **More than 25 scenarios**: shots from a car, killed officers, attacks, drunk, pedestrians hit, stolen emergency vehicle, escape by parachute, by water or on foot, high speed, five stars and more.
- **Unsolved killings**: the police do not know it was you, so the photo shows the crime scene and not you.
- **Real places and cars**: street, city or county, and the make and model of your car. The owner of a stolen car gives a made-up interview.
- **Some nonsense**: random animals, snacks, witnesses and culprits. Around 15 % of the articles are plain absurd, never when somebody was hurt, and you can change that.
- **Photos of the scene** from police bodycams, dashcams, helicopters, security cameras or a witness, taken in the game.

> *Conspiracy Forum: Chase Was Staged by the Weather*
> Users of an online forum are certain the latest police operation never happened. Proof: a blurry picture of a swarm of bees.

## Screenshots

<table>
  <tr><td><img src="assets/chase-1.jpg" alt="Article with a security camera photo: Police Chase Passes Same Crystal Healing Center Four Times"></td><td><img src="assets/chase-2.jpg" alt="The text of the same article"></td></tr>
  <tr><td><img src="assets/shootout-1.jpg" alt="Article with a photo of the scene: Street Closed for Hours After Shootout"></td><td><img src="assets/shootout-2.jpg" alt="The text of the same article"></td></tr>
</table>

## Status

Early version. Written for game build **1.0.2.1** only: on any other build the mod leaves the News app alone. Single player.

> **Photosensitivity warning:** every photo comes with a short white flash across the whole screen, and the view switches to another camera for about a third of a second. `flash = off` turns off the flash and the click, `photos = off` turns off all of it.

## Requirements

- Windows 10 or 11, a CPU with AVX2
- Your own copy of the game, build 1.0.2.1, running with Audacity6
- `AudacityHook.dll` and the package loader `a6modloader.dll` ([Audacity-6-Modloader](https://github.com/Audacity6L/Audacity-6-Modloader)) in the game's `mods` folder

This repository contains no game files.

## Install

1. Download `leonida-news-<version>.zip` from the releases.
2. Unpack it into the game folder, so that you get `mods\a6\news\news.dll`.
3. Start the game, or press **Insert** if it is running.

To update, do the same again. Your settings are kept. New articles only reach you if you delete `mods\a6config\news\news.txt` first (keep a copy if you changed it).

To uninstall, delete `mods\a6\news` and `mods\a6config\news`.

## Settings

`mods\a6config\news\news.txt` is created on the first start. Press Insert after changing it.

| Setting | Default | Meaning |
|---|---|---|
| `delay_min`, `delay_max` | `15`, `30` | Seconds until the article appears |
| `weird` | `15` | Percent of absurd articles, `0` to `100` |
| `photos` | `on` | Photos of the scene |
| `flash` | `on` | Camera click and white flash |

For a click of your own replace `camera.wav` in the same folder.

### Your own articles

The same file holds all texts:

```
[weird]
{animal} Joins Police Chase | {place} – Nobody knows where it came from, but {animal} ran along.~n~~n~A {job} filmed it.

[pool.animal]
an alligator
```

`Title | Text`, with `~n~~n~` for a new paragraph. `[pool.x]` holds random words for `{x}`; `{x2}` is a second, different one. The top of the file lists everything else.

The streets of the game are built in. To add or rename one, use `streets.tsv`. The game only gives the mod a number for each street; numbers without a name are listed in `mods\AudacityHook.log`.

## Good to know

- Photos stay in memory. Nothing is saved to disk or sent anywhere.
- Articles are gone after a restart or after pressing Insert.
- Photos wait until you stop aiming, so that there is no crosshair in them.
- If the game closes within ten seconds of a photo being used, the next start runs without photos once, in case the photo was the reason.
- Whether every scenario is recognised reliably is still being tested. The log says after each chase what the mod saw.

## Build

Needs Rust (the version in `rust-toolchain.toml`) and the Visual Studio C++ build tools.

```powershell
cargo test
.\package.ps1
```

`package.ps1` writes the zip and its checksum to `dist`. The mod is in `mod`, the parts of the Audacity6 SDK it needs are in `sdk`.

Releases are automatic: raise the version in `mod/mod.toml` and `mod/Cargo.toml`, run `cargo test` (it updates `Cargo.lock`), add a section to `CHANGELOG.md`, commit, then push a tag such as `v0.11.0`.

## Links

Have an idea for an article or a scenario? Tell us on [Discord](https://discord.gg/USJFxrpCM4).

- **Ideas, questions, bugs:** [Discord](https://discord.gg/USJFxrpCM4)
- **Audacity Launcher:** [Audacity-6-Launcher-Built](https://github.com/Audacity6L/Audacity-6-Launcher-Built)
- **Mod loader:** [Audacity-6-Modloader](https://github.com/Audacity6L/Audacity-6-Modloader)
- **Docs and server browser:** [Audacity-6-Docs](https://audacity6io.github.io/Audacity-6-Docs/servers.html)

## License

GPL-3.0-or-later, see [LICENSE](LICENSE).

Not affiliated with or endorsed by Rockstar Games or Take-Two Interactive. All articles are fiction.
