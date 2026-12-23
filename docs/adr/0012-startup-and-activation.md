# ADR-012 — Desktop handoff and window activation

Date 2026-12-22

Roadmap phases 4 and 5 cover the bar, dock and Activities. Phase 6
covers startup reliability, activation and reduced motion.

## Context

Explorer reads touchpad swipe assignments at startup. During an automatic
update the old UI restored the assignments, the quit helper checked for
pending changes, and the new UI suppressed swipes again. This could
request multiple Explorer restarts. A local trace measured over 30 seconds
between writing the settings and getting the taskbar back.

## Decision

The silent updater holds a session-local mutex during the handoff. The
outgoing UI still gives back the taskbar, work areas and saved registry
values. It records Explorer's PID in the existing pending reload file.
Both shutdown paths defer the restart. The incoming UI consumes the
marker only after suppressing swipes successfully for the same Explorer.
A missing or legacy marker, or a different PID, takes the ordinary path.
An older outgoing UI can still request its own restart on the first upgrade.

The bar paints before the Windows taskbar is hidden. DirectComposition
animates the first bar and persistent dock frames independently of the
message loop. Reduced motion skips the animation. The host can retry its
first heartbeat, and the watchdog starts timing only after receiving one.

The dock and Activities share a restore path. Target an enabled modal
dialog when its owner is disabled. If the requested window remains
minimized, hidden or outside the foreground, make one native switch
request with `SwitchToThisWindow`. Windows retains control over activation.
Avoid delayed focus retries that could override the next user action.

## Phase 6 update compatibility

The 2.3.0 and 2.4.0 setup logs showed a shutdown helper still holding
the installed CLI after the UI exited. Setup had already replaced the
other six executables when it aborted. During the 2.4.0 update the CLI logged
Explorer's return about 25 seconds after Setup gave up.

After shutdown the temporary CLI checks the installed CLI for exclusive
write access without modifying it. It waits up to 60 seconds before
stopping the indexer. A missing file is normal on first install. Setup
must stop before copying files if preparation fails. Install the CLI
first to limit the effect of a lock acquired after the check. Never
terminate the helper while it is restoring Explorer.

## Verification on Windows

1. Compare the UI log's bar paint and message loop times for cold starts
   and silent updates. Check Explorer's PID before and after a silent
   update with gestures enabled. Confirm a normal quit restores swipes.
2. Try reduced motion, an auto-hidden dock and displays at different DPI.
   Verify app bars reserve their final space throughout the entrance.
3. Cover and minimize Task Manager, then select it from the dock and
   Activities. Check keyboard input, including with a modal dialog open.
   Switch to another app during overview close and verify focus stays there.
4. Upgrade a pre-2.4 UI with touchpad gestures enabled. Verify Setup
   waits for the detached CLI to finish and then reaches both run entries.
   With the installed CLI held open past the deadline, verify all previous
   binaries remain untouched and the indexer stays available. Release the
   lock and retry.
