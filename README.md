# Cocos Creator Tools for OpenIDEA

Cocos Creator Tools is an independent plugin for Cocos Creator 3.8+ projects. It works in stock OpenIDEA and was tested with OpenIDEA 0.1.63 (plugin API 1.26) and Creator 3.8.8.

[Download v0.2.0](https://github.com/526077247/openidea-cocos/releases/tag/v0.2.0) · [Report an issue](https://github.com/526077247/openidea-cocos/issues)

## What you can do

- **Complete scripts.** Get suggestions for component members, class names, module imports and resource paths in TypeScript and JavaScript.
- **Navigate your project.** Jump to a component from `getComponent(Hero)`, follow an import or open the asset named in a resource load.
- **Edit shaders.** Use highlighting, completion, hover information, signature help and diagnostics in `.effect` and `.chunk` files.
- **Trace asset references.** Follow serialized references in scenes and prefabs. Right-click a script or asset in the editor or project tree and choose **Cocos Creator: Find Serialized References** to find its uses.

## Install

1. Download [cocos.creator-0.2.0.oiplugin](https://github.com/526077247/openidea-cocos/releases/download/v0.2.0/cocos.creator-0.2.0.oiplugin). Compare its SHA-256 with [SHA256SUMS](https://github.com/526077247/openidea-cocos/releases/download/v0.2.0/SHA256SUMS).
2. In OpenIDEA, open **Settings → Plugins**, choose the gear menu and select **Install plugin from disk…**. Select the downloaded package.
3. Open the project root containing `assets/` and either `package.json` or `tsconfig.json`. Trust the project to enable indexing. Creator can remain closed.

The package is signed by the community publisher `cocos`. If your marketplace index does not yet list this publisher, OpenIDEA may report **unknown publisher**. You can build the plugin from the tagged source below and select the resulting development folder in the same installation dialog.

## Project settings

Indexing runs in the background. Use **Cocos Creator: Rebuild Project Index** after changing shader paths. **Cocos Creator: Plugin Settings…** opens the plugin settings.

To include engine shaders, set `cocos.enginePath` to a project-relative directory. For example, if the project contains `engine/editor/assets/chunks/` and `engine/editor/assets/effects/`, enter `engine`. The plugin also recognizes `chunks/` and `effects/` immediately under the selected directory.

## Permissions

| Required capability | Purpose |
| --- | --- |
| `project.read` | Read scripts, shaders, asset metadata and manifests for navigation and completion. |
| `events` | Refresh the local index when project files and settings change. |

The plugin runs locally without network access, write permissions, subprocesses or a companion Creator extension.

## Build from source

Install a Rust toolchain supporting edition 2024 and the [OpenIDEA plugin CLI](https://github.com/l0ng-ai/openidea-plugins#publishing-a-plugin). The [manifest](openidea-plugin/plugin.toml) declares API compatibility, and [Cargo.lock](openidea-plugin/Cargo.lock) pins the Rust dependencies.

```sh
git clone --branch v0.2.0 https://github.com/526077247/openidea-cocos.git
cd openidea-cocos/openidea-plugin
rustup target add wasm32-wasip2
cargo test --locked
openidea-plugin build
openidea-plugin check .
```

After the build, select the `openidea-plugin/` folder containing `plugin.toml` and `dist/plugin.wasm` to install a local development build.

## License

[MIT](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) and the [included notices](NOTICE.md).
