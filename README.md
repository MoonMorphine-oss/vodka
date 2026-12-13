<div align="center">

<img src="./vodka-logo.png" width="420" alt="VODKA Apple Silicon Edition">

# VODKA — Apple Silicon Edition

### Bringing Xbox Series compatibility to Apple Silicon 

[![Status](https://img.shields.io/badge/Status-Experimental-orange?style=for-the-badge)](https://github.com/MoonMorphine-oss/vodka)
![Platform](https://img.shields.io/badge/Platform-Apple%20Silicon-black?style=for-the-badge&logo=apple)
![Language](https://img.shields.io/badge/Language-Rust-orange?style=for-the-badge&logo=rust)
[![License](https://img.shields.io/badge/License-GPL--3.0-blue?style=for-the-badge)](LICENSE)

[![Build](https://github.com/MoonMorphine-oss/vodka/actions/workflows/build-rosetta.yml/badge.svg?branch=rosetta-bmi)](https://github.com/MoonMorphine-oss/vodka/actions)

**Compatibility · Performance · Apple Silicon**

[Development Branch](https://github.com/MoonMorphine-oss/vodka/tree/rosetta-bmi) ·
[Issues](https://github.com/MoonMorphine-oss/vodka/issues) ·
[Upstream Project](https://github.com/skuza-oss/vodka)

</div>

---

> [!WARNING]
> This is an experimental, unofficial fork under active development.
> Successful gameplay has not yet been achieved on Apple Silicon.
> No stable macOS-compatible release is currently available.

## About

VODKA Apple Silicon Edition is an independent community fork of VODKA, focused on adapting its Xbox Series compatibility runtime to Apple Silicon Macs through CrossOver and Rosetta 2.

The project aims to overcome CPU instruction compatibility limitations while preserving the original runtime's correctness, stability and performance.

## Development priorities

- Apple Silicon CPU compatibility
- Software emulation of unsupported x86 instructions
- Direct3D 12 compatibility through D3DMetal
- Memory management and unified memory optimization
- Shader compatibility
- Stable frame pacing
- Reproducible builds and automated testing

## Current development status

| Component | Status |
| :--- | :--- |
| Rosetta-compatible runtime compilation | Completed |
| Command-line runtime | Working |
| Xbox executable inspection | Working |
| Import resolution | Initial test passed |
| Replacement shader loading | Initial test passed |
| Direct3D 12 device initialization | Initial test passed |
| BMI1 / BMI2 instruction emulation | In development |
| F16C instruction emulation | Experimental |
| First rendered frame | Pending |
| Loading screen | Pending |
| Main menu | Pending |
| Gameplay | Pending |
| Performance optimization | Pending |

## Compatibility

| Processor | Unified memory | Status |
| :--- | :---: | :--- |
| Apple M1 | — | Untested |
| Apple M2 | — | Untested |
| Apple M3 | — | Untested |
| Apple M4 | 16 GB | In development |
| Apple M5 | — | Untested |

### Primary development environment

| Component | Configuration |
| :--- | :--- |
| Hardware | Mac mini M4 |
| Unified memory | 16 GB |
| Operating system | macOS Sequoia 15.3.1 |
| Compatibility layer | CrossOver Preview 26 |
| Graphics backend | D3DMetal |
| CPU translation | Rosetta 2 |
| Console profile | Xbox Series S |
| Build environment | GitHub Actions |

## Performance target

The long-term objective is to achieve stable gameplay at 30 FPS or higher on Apple Silicon hardware, where technically feasible.

This is a development target, not a measured benchmark or a performance guarantee.

| Metric | Target |
| :--- | :--- |
| Frame rate | 30+ FPS |
| Output resolution | 1080p |
| Frame pacing | Stable |
| Memory usage | Optimized for unified memory |
| Visual quality | Balanced |

No Apple Silicon gameplay benchmarks are available yet.

## Roadmap

### Phase 1 — Runtime compatibility

- [x] Compile with baseline x86-64 CPU target
- [x] Launch the command-line runtime
- [x] Inspect the Xbox executable
- [x] Resolve imports in initial testing
- [x] Initialize the Direct3D 12 device
- [x] Load replacement shaders
- [ ] Complete CPU instruction compatibility
- [ ] Validate instruction emulation correctness

### Phase 2 — Graphics and gameplay

- [ ] Render the first frame
- [ ] Reach the loading screen
- [ ] Reach the main menu
- [ ] Validate gameplay
- [ ] Validate audio and input
- [ ] Resolve stability issues

### Phase 3 — Performance

- [ ] Profile CPU emulation overhead
- [ ] Optimize shader compilation
- [ ] Optimize unified memory usage
- [ ] Improve frame pacing
- [ ] Benchmark Apple Silicon hardware
- [ ] Evaluate the 30 FPS target

### Phase 4 — Public release

- [ ] Installation documentation
- [ ] Automated release packaging
- [ ] Compatibility database
- [ ] SHA-256 checksums
- [ ] Experimental public release
- [ ] Official project website

## Downloads

Experimental development builds may be available through GitHub Actions.

No stable Apple Silicon release is available at this time.

[View development builds](https://github.com/MoonMorphine-oss/vodka/actions)

## Contributing

Contributions are welcome, especially in the following areas:

- Rust development
- x86-64 instruction emulation
- Apple Silicon optimization
- Wine and CrossOver compatibility
- Direct3D 12 and Metal
- Graphics debugging
- Automated testing

Please include your hardware configuration, software versions and relevant diagnostic information when reporting an issue.

Do not upload copyrighted game files, proprietary binaries or sensitive information.

## Credits and legal notice

This project builds upon the work of:

- **skuza** — Original VODKA project
- **larp contributors** — Xbox compatibility runtime
- **VIctory contributors** — Original compatibility layer
- All upstream developers and open-source contributors

Apple Silicon adaptation maintained by **MoonMorphine-oss**.

This project is distributed under GPL-3.0-or-later and retains the original upstream licensing and attribution.

This repository does not distribute proprietary game files. Users must supply their own lawfully obtained files.

This is an unofficial community project and is not affiliated with Apple, Microsoft, CodeWeavers, Rockstar Games or Take-Two Interactive.

---

<div align="center">

## Built for Apple Silicon. Driven by open source.

**Experimental today. Building toward tomorrow.**

</div>

---

# Original VODKA documentation

The following documentation is preserved from the upstream VODKA project. Its Windows-specific features, requirements and performance benchmarks do not represent verified Apple Silicon compatibility.

