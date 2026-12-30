# Cordrust: what is ours

Cordrust is [gravecord](https://github.com/LoreanXavier/gravecord) (by LoreanXavier) plus what this file lists. It
is the checklist for merging upstream: everything here must still be there, and still work, after a merge. Anything
not listed came from gravecord, so in a conflict upstream's version wins unless it breaks something listed here.

Update this file in the same commit as any new Cordrust feature.

- Branch: `fockytv`. Remotes: `origin` = gravecord, `fockytv` = github.com/FelipeMayerDev/cordrust.
- Last upstream merge: gravecord `main` at `8d78f0f0` (2026-12-25, after 0.7.0), released in Cordrust 0.9.0. Before it: `69733b1e`
  (Cordrust 0.7.0 and 0.8.0).

## How to merge upstream

1. `git fetch origin '+refs/heads/*:refs/remotes/origin/*'`, then `git merge --no-ff --no-commit origin/main`.
2. Resolve conflicts with this file open. Prefer upstream's code and re-apply our part on top of it. Don't keep our
   old copy of something upstream rewrote.
3. `patches/gpui.patch` is generated: take upstream's patch and re-apply our hunk (see [gpui](#gpui-patch)), then
   regenerate the file from a clean `vendor/zed` checkout.
4. Look for new user-facing "gravecord" strings in upstream's diff (the [names rule](#name-and-branding)):
   `git diff <last merge> origin/main -- app/src | grep '^+' | grep -o '"[^"]*[Gg]ravecord[^"]*"'`.
5. Run the [checks](#checks-after-a-merge), then build and release.

## Name and branding

The product is **Cordrust**. gravecord's NOTICE (GPLv3 section 7) asks forks for their own name and icon and for
credit to gravecord. Internal names stay `gravecord` so merges stay simple and existing installs keep their data.

| Ours | Where |
|---|---|
| Executable `cordrust` / `cordrust.exe` (the package stays `gravecord`) | `[[bin]]` in `app/Cargo.toml`; `logging.rs` also accepts `cordrust` tracing targets |
| Displayed name "Cordrust": window title, tray (Open/Restart/Quit), start errors, native dialogs, update notes, settings section and page, DiscordDevBanner, PasscodeLock texts, window settings, Quoter watermark, notifications app name, Windows version info (`PRODUCT`) | the string literals in `main.rs`, `instance.rs`, `tray*.rs`, `ui/settings*.rs`, `ui/plugin_hooks/{title,passcode_lock,plugin_commands,discord_dev_banner}.rs`, `ui/update_button.rs`, `plugins/{quoter,registry}.rs`, `notifications/linux.rs`, `crates/dc-release/src/version_info.rs`, `app/build.rs` |
| Report a Bug offers only our GitHub issues, not gravecord's #help forum; the report file is `cordrust-report-*.zip` | `ui/settings/tester.rs`, `bug_report.rs` |
| Process name `cordrust` (`PR_SET_NAME`) | `run()` in `main.rs` |
| Credit line "Based on gravecord by LoreanXavier" on the Cordrust settings page | `ui/settings/tester.rs` |
| Cordrust icon (artwork in `app/assets/branding/gravecord/`, folder name kept), README icon and the generator | `tools/gen-brand-icons.py`, `docs/media/icon.svg` |
| Plugin origin `Origin::Cordrust` ("Made for Cordrust") for our own plugins | `plugins/registry.rs`, `ui/settings/mods.rs` |
| README header (fork notice, download badge), PRIVACY.md | `README.md`, `PRIVACY.md` |

These stay `gravecord` on purpose: data and config folders, storage keys, app_id / `StartupWMClass`, desktop file
name `gravecord.desktop`, the spoken clip command "gravecord, clip that" (its model is trained on the word), the asset folder `branding/gravecord`, crate and package names, and the "Gravecord" icon
set name and "Made for gravecord" label (both credit upstream).

## Releases and updates

| Ours | Where |
|---|---|
| Repository `FelipeMayerDev/cordrust`: the updater feed, "All releases" and "Report a bug" all come from it | `repository` in `Cargo.toml`, the `FelipeMayerDev/cordrust` literals in `app/src/updater.rs` and its tests |
| Our own Ed25519 release key. The seed lives in `~/cordrust-release-keys` and must never be committed | `app/src/release_key.rs`, `keys_dir()` in `xtask/src/package.rs` |
| `fockytv` counts as a release branch for `cargo xtask package*` | `RELEASE_BRANCHES` in `xtask/src/package.rs` |
| Linux: self-updating `cordrust-<ver>-x86_64.AppImage` with `.zsync` and a signed `.manifest`, made by `cargo xtask package-linux --appimage` (podman); `libvpx` in the container | `xtask/src/package_linux.rs` (`NAME`, `--bin`), `packaging/appimage/*`, `packaging/linux/gravecord.desktop` (`Name=Cordrust`, `Exec=cordrust`), `is_appimage_asset` in `updater.rs` |
| Windows: portable zip only, no installer, cross-built from Linux | `tools/cross/*` (`build-gravecord.sh`, `build-libvpx.sh`, `fetch-tools.sh`, `package-portable.sh`, `compat-libs/`, `patches/gpui-runtime-shaders.patch`, `README.md`) |
| Windows: the portable copy updates itself from the button, from the zip and its signed `.manifest` | `Asset::Portable`, `portable_dir`, `replace_portable` in `updater.rs`, `start_successor_at` in `relaunch.rs`, `unzip` in `plugins/zip_preview.rs`, `cargo xtask sign-portable` in `xtask/src/package.rs` |
| The AppImage and the portable copy find a new version without GitHub's API, whose hourly limit an internet address can run out of | `latest_page`, `latest_tag`, `release_from_page`, `release_notes` in `updater.rs` |
| A ready update is announced in a notification, whose click is the button's | `announce_update` in `ui/update_button.rs`, `Action::InstallUpdate` in `plugin_hooks/plugin_notifications.rs` |
| A Windows copy that is neither installed nor that portable package checks Cordrust's releases and offers the download page ("Download" in Settings > Cordrust) | `portable_check` and `portable_offer` in `updater.rs`, `Status::portable_offer`, `UpdaterAction::OpenReleases` in `ui/settings/tester.rs` |

Release steps: see the build notes in `tools/cross/README.md`. Files go to `gh release create v<ver> -R
FelipeMayerDev/cordrust --target fockytv`.

## FockyTV plugin

A port of the Vencord FockyTV plugin: Go Live goes to FockyTV's server, plus lives, cameras and the watch room.

| Part | Where |
|---|---|
| Plugin definition, settings and notices (Portuguese, as in the original) | `app/src/plugins/fockytv.rs`, `FockyTV` in `plugins/registry.rs` and `plugins/tags.rs`, `PLUGINS.md` |
| Network side: Go Live mirrored or taken over through LiveKit or P2P, watching lives, the jam room, soundboard relay | `app/src/net/fockytv.rs`, `app/src/net/fockytv/camera.rs`, `Request::StreamLocal` and friends in `net.rs` |
| UI side: FockyTV lives shown as Go Live, cameras, the live badge, viewers | `app/src/ui/plugin_hooks/fockytv.rs`, `ui/plugin_hooks/fockytv/camera.rs`, hooks in `voice_video.rs`, `voice_view.rs`, `dm_call_view.rs` (`camera_badge`), `stream_menus.rs`, `video_pip.rs` |
| Overlay: who watches your live (eye icon) and the LIVE badge for FockyTV streams | `ui/overlay.rs`, `ui/overlay_video.rs`, `ui/settings/overlay_page.rs` |
| Soundboard from every server while watching (insider) | `soundboard_enabled()` in `ui/soundboard.rs` |
| Crates: FockyTV server API and jam (`dc-fockytv`), LiveKit client (`dc-livekit`), WHIP publisher (`dc-whip`) | `crates/dc-fockytv`, `crates/dc-livekit`, `crates/dc-whip` |
| Voice hooks: `StreamMirror` (a second consumer of a Go Live's encoded video and Opus audio), `share_locally` (Go Live with no Discord connection), external streams fed to the video hub | `crates/dc-voice/src/lib.rs`, `stream_conn.rs` (`mirror` through `start_capture` and `run`, the audio loop also encodes for the mirror), `video/external.rs`, `video/mod.rs`, `video/sender.rs` |
| VP8 decoding for LiveKit lives: libvpx decoder, and `LiveDecoder` accepting `VideoCodec::Vp8` (rides the H.264 `Decoder` path) | `crates/dc-media/src/decode/vp8.rs`, `decode/mod.rs`, `crates/dc-media/build.rs`, `Decoders::codec` in `dc-voice/src/video/receive.rs` |

## P2PShare plugin

Screen and camera straight between the members of a call, with no server and apart from FockyTV.

| Part | Where |
|---|---|
| Plugin definition and setting | `P2PShare` in `plugins/registry.rs` and `plugins/tags.rs`, `PLUGINS.md` |
| Announcements, offers and answers, the WebRTC sessions of sharer and viewer | `app/src/net/p2p_share.rs`, `Request::PluginP2pShare` in `net.rs` |
| Buttons, tiles, camera subscriptions, viewers | `app/src/ui/plugin_hooks/p2p_share.rs`, `Call::p2p` in `ui/voice.rs`, hooks in `voice_video.rs`, `voice_view.rs`, `overlay.rs` |
| The call's side channel: messages in the padding of Opus packets | `crates/dc-voice/src/side_channel.rs`, `Step::Side` in `capture.rs`, the audio send and receive paths of `session.rs` |
| Direct viewer with sound | `Subscriber::direct` in `crates/dc-livekit/src/lib.rs` |

## Shared controller (Go Live gamepad)

Viewers of your Go Live can ask to play with a virtual gamepad, and the host grants or revokes it.

| Part | Where |
|---|---|
| Pairing, protocol, virtual devices (Linux uinput, Windows ViGEm) | `crates/dc-shared-controller` |
| UI: request button in the middle of the call bar, host panel, session synced across streams | `app/src/ui/shared_controller.rs`, `shared_controller_panel` in `voice_view.rs` and `dm_call_view.rs` |
| Transport: the live's LiveKit room, or the data channel of a P2P share | `crates/dc-livekit/src/control.rs`, `Hub::controller` in `app/src/net/p2p_share.rs`, `Event::Control` in `crates/dc-whip`, `DirectConfig::control` in `crates/dc-livekit` |
| Windows gamepad libraries in the portable package | `tools/cross/package-portable.sh`, `fetch-tools.sh` (SDL2), `compat-libs/ViGEmClient.dll`, built by `packaging/windows-gamepad-runtimes.ps1` |

## Voice, camera and media

| Ours | Where |
|---|---|
| RNNoise noise suppression option (nnnoiseless) | `Suppression::RNNoise` and the `rnnoise` stage in `crates/dc-voice/src/process.rs` (after `run_network`, so the voice gate hears the raw sound), the fourth entry of the suppression select in `ui/settings/voice.rs` |
| Camera on/off sounds only for people already in the call | `ui/voice_sounds.rs`, `ui/voice.rs` (`sync_camera_sounds`) |
| Camera preview: a picture-only preview with no encoder (`Camera::start_preview`), webcam decoding fallback, letterboxing, Windows camera listing on its own thread, one entry per Windows camera | `crates/dc-media/src/camera/{mod,format,linux,windows}.rs`, `picture.rs`, `ui/settings/voice_camera.rs` (and the V4L2 id migration in `chosen`) |
| Camera pictures shrunk while still 4:2:0 (`shrink_yuv`, `shrink_plane`; upstream's `shrink` takes 4 channels only) | `crates/dc-media/src/picture.rs` |
| Old numeric V4L2 camera ids migrated to `/dev/videoN` | `chosen()` in `ui/settings/voice_camera.rs` |
| Video tiles: fitted rendering (`render_image_fitted`), `ShownSizes::visible` | `ui/video_tiles.rs` |
| High GPU scheduling priority during screen share (Windows) | `GpuPriority` in `crates/dc-media/src/throttle.rs`, `screen/worker.rs` |
| Linux media shut down cleanly on quit | `stop_linux_media_on_quit` in `ui/voice_video.rs`, called from the quit handler in `ui.rs` |

## Linux desktop

| Ours | Where |
|---|---|
| OmarchyTheme plugin: follows Omarchy's colours and light/dark mode | `app/src/plugins/omarchy_theme.rs`, `ui/plugin_hooks/omarchy_theme.rs`, `resolve_color()` and the `omarchy_generation` key in `ui.rs`, `Look::omarchy` in `ui/color_memo.rs` (without it a theme change keeps the old colours), `stop_omarchy_theme` in `shell.rs` |
| Close to tray on Hyprland (parks the window on a special workspace) | `hide_window` / `show_window` in `app/src/tray/linux.rs` |
| Old data folder under `$XDG_DATA_HOME` kept when it holds `storage.json` | `data_dir()` in `app/src/storage.rs` |
| Logins saved by the fork's old Secret Service backend still read | `legacy_attributes` in `crates/dc-auth/src/credentials/linux.rs` |
| Wayland: the window's own controls (close, minimize, maximize) handled on press | our hunk in `patches/gpui.patch` (`hit_test_window_control` in `gpui_linux/src/linux/wayland/window.rs`) |

## Server list position

Settings > Appearance > Server list position: left (Discord's), top, right or bottom, kept in `server-list-position`.
On top the servers are part of the title bar (48px, 32px icons; desktop tabs get a row of their own); at the bottom
they share their row with the user panel. A theme that lays out the window itself keeps its title bar and user panel,
and gets the servers as a row of their own.

| Ours | Where |
|---|---|
| The setting, its picker and the two questions the layout asks (`in_title_bar`, `beside_user_panel`) | `app/src/ui/rail_place.rs`, `Page::Appearance` in `ui/settings.rs` |
| Geometry, on top of upstream's horizontal list for themes: Home, Add a Server and Discover stay put and only the servers scroll | `horizontal_rail`, `top_bar_height`, `themed_rail_width`, `rail_inset`, `page_left`, `user_panel_cover`, `tabs_row_height`, `titlebar` and `rail` in `ui.rs`; `main_row` in `ui/settings/voice/extra.rs`; `style_of_rail` in `ui/regions.rs` |
| Tile size (`avatar()`, `folder_side()` instead of 40 and 48), the pill, tooltips and "NEW" mentions on every side. New rail tiles from upstream must use `rail_folders::avatar()` | `ui/rail_folders.rs`, `ui/motion/rail.rs`, `ui/tooltip.rs`, `ui/rail_mentions.rs`, `ui/unread_dms.rs` |
| Popouts placed from the page's left edge use `page_left()`, not `combined_sidebar_width()` | `composer_plus.rs`, `soundboard.rs`, `voice_view.rs`, `guild_guide.rs` |

## MCP (AI agents)

Off by default. Settings > Cordrust > MCP (below Themes) turns it on and warns that automating the account can get it
banned.

| Part | Where |
|---|---|
| Server: loopback TCP, port in `<data dir>/mcp-port`, token, MCP JSON-RPC, rate limits, audit log (`mcp-audit.log`) | `app/src/mcp.rs` |
| Bridge an agent starts: `cordrust --mcp` with `CORDRUST_MCP_TOKEN` | `mcp::bridge`, first lines of `run()` in `main.rs` |
| Tool answers from the stores: whoami, list_servers, list_channels, list_dms, read_messages, find_member (loaded members only; nothing fetched) | `app/src/ui/mcp.rs`, `Update::Mcp` / `Update::McpConnection` in `net.rs` and `ui.rs` |
| Sending (phase 2): send_message and send_dm. Typing shown first (`__typing`, about 5 characters a second, 2 to 12 s), then the composer's path (`start_local_text`, `send_person_dm`). Global limits: 2 at once, 4/min, 100/day, 5 s apart per channel, no repeat in 10 min; new DMs 3/hour, 10/day, only to people sharing a loaded server or with a DM already, never to bots; no @everyone, @here or role mentions, at most 3 mentions | `check_content`, `Sending`, `send_as_person` in `mcp.rs`; `mcp_check`, `mcp_send` in `ui/mcp.rs` |
| Settings page | `app/src/ui/settings/mcp.rs`, `Page::Mcp` in `ui/settings.rs` |

Planned: per-server allow lists, a title bar indicator while an agent is connected.

## Small fixes

| Ours | Where |
|---|---|
| Raw mention scan steps over a multibyte first character correctly | `app/src/editor_atoms.rs` |
| Voice channels a member does not follow are listed at the end of the channel list, with the "Show All" / "Hide Voice Channels" button | `voice_section` in `ui/channel_browser.rs`, `voice_section_header` and `voice_section_button` in `ui.rs`, `navigable_channels` in `ui/keyboard/actions.rs` |

## gpui patch

`patches/gpui.patch` = upstream's patch + our Wayland hunk. To rebuild it after a merge:

```sh
git -C vendor/zed worktree add --detach /tmp/zwt <pinned commit from README>
# apply the previous upstream patch, commit; apply our previous patch, commit; diff the two = our hunk
# then on a clean checkout: apply upstream's new patch, commit, `git apply -3` our hunk,
git -C /tmp/zwt diff --src-prefix=a/ --dst-prefix=b/ <pinned commit> > patches/gpui.patch
```

Then reset `vendor/zed` and `git apply ../../patches/gpui.patch`.

## Checks after a merge

- `cargo check -p gravecord --bin cordrust` (with the Linux build env in `tools/cross/README.md`).
- `cargo test -p gravecord --bin cordrust -- updater:: settings:: plugins:: mcp:: storage::` and
  `cargo test -p xtask package`. `plugins::registry` wants `DEFS` in name order and `plugins::tags` wants a tag for
  every plugin.
- A Windows cross-build. Don't run it at the same time as the Linux build.
- Grep for new user-facing "gravecord" strings (step 4 above).
