# SpeakUp!

Run `npm run build` before running `cargo test --locked --manifest-path src-tauri/Cargo.toml`. The Rust build embeds the frontend.

## Design system

The UI vendors the McMaster Sync tokens and component styles in `src/design-system/`. Set `data-theme` to `light` or `dark` on the root element. Use the existing tokens for colours, spacing, type, and state. Keep the mixer and settings accessible by keyboard as well as pointer.
