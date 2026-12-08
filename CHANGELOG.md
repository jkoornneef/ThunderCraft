# Changelog

All notable changes to ThunderCraft will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-07

First public release.

### Added

- Photo viewer inspired by ACDSee 2020: folder browsing, single-photo
  view, sorting, selection basket, and batch operations (rotate,
  flip/mirror, resize, convert, rename, copy, move, duplicate, delete).
- Photo-description sidecars: same-name `.txt` files are shown as the
  photo's description, with blurry/subjectless quality badges and
  search support.
- Face recognition (People tab): faces are fingerprinted and stored
  locally in `faces.db`; teaching people and rebuilds are supported.
  Everything stays on your computer.
- Headless CLI (`thundercraft --cli ...`, or any command as the first
  argument) with transforms, file operations, JSON batch action
  files, `--dry-run`, `--json`, and rename templates.
- MCP server over stdio with 13 tools, plus optional loopback HTTP
  transport (`POST /mcp`, `GET /health`; remote binds require
  `--allow-remote` and `THUNDERCRAFT_MCP_BEARER_TOKEN`).
- Live window control channel (`--control`) exposing the running
  window's folder, selection, and basket over loopback HTTP.
- Windows `build-debug.bat` / `build-release.bat` convenience scripts.
