# pcb-live KiCad plugin

A **pcb-live** button in KiCad's PCB editor toolbar. One click opens the
pcb-live viewer on the board you have open, synced both ways. It replaces
the manual three-terminal setup.

## What the button does

KiCad runs `launch.py` in the plugin's own Python environment. KiCad
creates that environment from `requirements.txt` the first time the button
is used, and passes it the API socket of the PCB editor that launched it.
`launch.py` then:

1. starts `pcb-bridge`, unless something already listens on port 9420;
2. starts the sync daemon (`sync_daemon.py`, from
   `integrations/kicad10_ipc`) on that KiCad;
3. opens `pcb-viewer --connect ws://127.0.0.1:9420`.

When you close the viewer, the launcher stops the daemon, and stops the
bridge if it started it. Clicking the button again while the viewer is
open does nothing. Everything logs to `%LOCALAPPDATA%\pcb-live\launcher.log`.

## Build and install it locally

From the repo root:

```powershell
python integrations/kicad_plugin/package.py --install
```

This builds release copies of `pcb-bridge` and `pcb-viewer` in
`target/plugin`, so a viewer you have open from `target/release` doesn't
block the build. It assembles the plugin in `dist/kicad_plugin/plugin` and
copies it to `Documents\KiCad\10.0\plugins\pcb-live`. Then, in KiCad:

- **Load the plugin.** Restart KiCad so the PCB editor finds it.
- **Allow the first-run download.** The first click creates the plugin's
  Python environment and installs `kicad-python` and `websockets` from PyPI.
  That takes a moment and needs the internet once.
- **If the button doesn't appear,** check that it's ticked under
  Preferences → PCB Editor → Action Plugins.

After pulling changes, run the command again to rebuild and reinstall.

## Publishing to the Plugin and Content Manager

KiCad's "marketplace" is the Plugin and Content Manager (PCM). Its official
repository is the GitLab project
[kicad/addons/metadata](https://gitlab.com/kicad/addons/metadata). A package
gets in by a merge request that adds a metadata file pointing at a zip you
host yourself.

`package.py` already produces both halves in `dist/kicad_plugin`:

- `pcb-live-<version>.zip`: the PCM package. It holds `metadata.json`,
  `plugins/` (the plugin folder) and `resources/icon.png`. It can be installed
  as-is with Plugin and Content Manager → **Install from File…**, which is the
  best test of the package before publishing.
- `metadata.json`: the repository entry, with the zip's SHA-256, download
  size and install size.

To publish:

1. **Host the code and the zip publicly.**
   - Push the repo to GitHub or GitLab.
   - Attach the zip to a release, for example `v0.1.0`.
   - The PCM requires a public `download_url`.
2. **Regenerate the repository entry with that URL:**
   ```powershell
   python integrations/kicad_plugin/package.py --skip-build --download-url https://github.com/<you>/pcb-live/releases/download/v0.1.0/pcb-live-0.1.0.zip
   ```
   Rebuild only if the code changed: the hash must match the zip you
   uploaded.
3. **Fill in the gaps in `metadata.json`.**
   - Add an author contact, such as a web page or the repo URL; the
     reviewers need some way to reach you.
   - Add `resources` links (homepage, repository) and a `description_full`
     you're happy with.
   - Change `status` from `testing` to `stable` when it's ready.
4. **Open the merge request.**
   - Fork `kicad/addons/metadata`.
   - Add `packages/com.github.pmwray.pcb-live/metadata.json` and `icon.png`
     (64×64; `resources/icon.png` in the zip is one).
   - Open a merge request.
   - The repo's CI checks the schema, hashes and sizes, then a maintainer
     reviews it.
5. **For each new version,** append an entry to `versions` in the same file
   and open another merge request.

Things that matter for a public release:

- **Platforms.** The package bundles binaries for the platform it was built
  on: Windows today, so the metadata says `"platforms": ["windows"]`. To ship
  for Linux and macOS, build on each one, or in CI, and either publish one
  package per platform or bundle all of them and pick one in `launch.py`.
- **Python.** The PCM installs IPC plugins and KiCad creates their Python
  environment from `requirements.txt`. Users need a Python interpreter set
  in Preferences → Plugins, which KiCad ships on Windows.
- **The bridge has no authentication.** It only listens on 127.0.0.1 by
  default; keep it that way for a public package.
