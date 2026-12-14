# Notes for coding agents

## App version

- The version lives in three files that must always match: `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml` (then `Cargo.lock` follows on the next build).
- Settings shows it at the bottom (`Pinhole x.y.z`), read from `package.json` by `src/components/SettingsDialog.tsx`. Bumping `package.json` updates it; never hardcode the number in the UI.
- When a release changes the version, bump all three files in the same commit.

## Other conventions

- Every UI string goes in both `src/locales/en.json` and `src/locales/fr.json` (French uses "tu" and the ’ apostrophe).
- Dialogs must fit the small app window: keep the header and buttons in view and let the content scroll (see `SettingsDialog.tsx`).
- `npm run dev` then open `/?demo` to try the UI in a browser without the Rust side; `src/demo.ts` mocks the backend commands, so update it when a command changes.
- Before committing: `npx tsc --noEmit`, `npm run build`, and in `src-tauri`: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
