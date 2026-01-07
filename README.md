# dl

A terminal UI (TUI) download manager written in Rust using Cursive.

## Features

- Multiple concurrent downloads with a simple queue
- Pause/resume (HTTP Range) and cancel
- Per-download speed and ETA
- Persistent queue/state (survives restarts)
- Remove from list (keep files or delete files)

## Build

```bash
cargo build --release
```

## Run

```bash
cargo run
```

You can also pass URLs as arguments (added as “start now”):

```bash
cargo run -- https://example.com/file1.zip https://example.com/file2.iso
```

## Key bindings

- a: add a download
- p: pause/resume/restart selected download
- x: cancel selected download
- r: remove selected download from list (keeps files)
- d: remove selected download from list and delete files
- + / -: increase / decrease concurrency
- q: quit

## Add dialog modes

When adding a URL (a), you can choose:

- Start now: prioritized ahead of existing queued items; starts as soon as a slot is free
- Queued: added to the queue
- Paused: added but not scheduled until you resume it (p)

## Files and persistence

- Downloads are written under `downloads/`.
- In-progress downloads use a `.part` file and are renamed to the final name on completion.
- App state is stored at `downloads/state.json`.

## Creating releases (GitHub Actions)

This repository includes a workflow that builds release artifacts when you push a version tag.

Example:

```bash
git tag v0.1.0
git push origin v0.1.0
```

If you pushed tags before the workflow existed on `main`, nothing runs retroactively.
Create a new tag (or delete + re-push a tag) to trigger the workflow.

The workflow creates a GitHub Release and uploads platform builds for:

- Windows (zip)
- macOS (tar.gz)
- Linux (tar.gz)
