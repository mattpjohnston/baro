# Local patch to GPUI Linux 0.3.0

Source: the crates.io release of `gpui_platform_linux` 0.3.0, published from
zed-industries/gpui commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`.
The original archive's SHA-256 is
`661f1ddbc3dd778f083f4bdffc931dfc13ad02c6d4c1b6b434c4b85dbcf12f51`.
The upstream Apache-2.0 license and published manifests are retained.
The standalone crate lockfile is omitted because Baro's workspace lockfile
pins this dependency's resolved versions.

Baro issue [#21](https://github.com/mattpjohnston/baro/issues/21)
reproduces a crash when Sway delivers `wl_keyboard.modifiers` ahead of a
keymap. The local change retains the latest pending modifier mask, applies
it when the keymap arrives, and guards key events until a keymap is available.
See upstream [GPUI #494](https://github.com/zed-industries/gpui/pull/494).
Remove this path patch when a verified published release fixes the issue.
