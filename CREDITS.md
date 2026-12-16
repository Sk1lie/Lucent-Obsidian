# Credits

## Upstream

This repository is a fork of [Lucent Obsidian](https://github.com/Ayoub-Yone/Lucent-Obsidian) by [Ayoub-Yone](https://github.com/Ayoub-Yone) and its contributors, licensed under the MIT License.

## Orchard Core (concepts only)

Lucent's module vocabulary borrows ideas from [Orchard Core](https://github.com/OrchardCMS/OrchardCore),
the open-source .NET CMS by the .NET Foundation and contributors, licensed under the BSD 3-Clause License
([LICENSE.txt](https://github.com/OrchardCMS/OrchardCore/blob/main/LICENSE.txt)).

Ideas taken, re-implemented from scratch:

- **Modules you can switch on and off** (Orchard "features"): Settings › Modules hides a widget module from the
  dock and the picker without losing its place in the layout (`disabledModules`).
- **Recipes**: a JSON file that sets up a site in one step in Orchard; here a `.lucent-recipe.json` holds a dock
  layout and its look.
- **Declared capabilities per module** (Orchard module manifests): each widget lists what it reads or changes on
  the PC (`capabilities`), shown as badges in Settings › Modules.

No Orchard Core source code, assets or text are included in Lucent.

## Libraries

Dependencies keep their own licenses, listed in `Cargo.toml` and the crates' manifests (winit, wgpu, the `windows`
crate, rusqlite, reqwest, qrcode, tungstenite, naga and the others). `vendor/glyphon` is a patched copy of
[glyphon](https://github.com/grovesNL/glyphon) (MIT, Apache 2.0 or zlib). The Inter typeface is under the SIL Open Font
License (`crates/lucent-render/fonts/Inter-LICENSE.txt`). Glyphs come from [Lucide](https://lucide.dev) (ISC).
The built-in `Liquid` wallpaper shader (`crates/lucent-wallpaper/src/shaders/liquid_ribbon.wgsl`) is a native WGSL port inspired by RetroArch Pipeline Ribbon (Steam Workshop `3656537021`).
Brand logos belong to their owners.
