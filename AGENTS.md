# Oryva-Native development rules

- Preserve existing Oryva application behavior, account isolation, API contracts, visual layout and update channels. The stable Electron/React version remains a reference.
- For normal launches, use and recommend only `oryva-native` from any directory. Do not instruct the user to change directories, run a binary by path, or use `cargo run`.
- Deliver optimized release builds only, unless the user explicitly requests a debug build. Never substitute a debug build if a release build is interrupted or fails. For Android, run `ORYVA_PREVIEW_RELEASE=1 bash scripts/android-preview.sh` from `oryva-prototype/` (add `ORYVA_PREVIEW_ARM64_ONLY=1` for ARM64 only). Verify the preview signature and APK integrity, then provide the checked file in Downloads with `release` and the ABI in its name.
- Keep the default launcher on the local `main` checkout. Before reporting a desktop change as available, verify `oryva-native --which` points to the release you tested. Never select a different worktree by build time alone.
- Build the Rust workspace with `cargo test --locked --workspace -j 2` and `cargo build --locked --release -p oryva-ui -j 2` from `oryva-prototype/`. Require Linux, Windows and macOS CI on the exact commit before promotion. Real audio devices and authenticated parity are separate acceptance tests.
- No production deployments, signing keys, password/token material, personal snapshots, downloaded copyrighted audio, or private account data in this repository. Use synthetic fixtures only.
- Maintain `oryva-prototype/MIGRATION_PLAN.md`; code present is not equivalent to verified implementation.
- Avoid unrelated rewrites and preserve rollback paths.
