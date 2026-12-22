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

## Verification on Windows

1. Compare the UI log's bar paint and message loop times for cold starts
   and silent updates. Check Explorer's PID before and after a silent
   update with gestures enabled. Confirm a normal quit restores swipes.
2. Try reduced motion, an auto-hidden dock and displays at different DPI.
   Verify app bars reserve their final space throughout the entrance.
3. Cover and minimize Task Manager, then select it from the dock and
   Activities. Check keyboard input, including with a modal dialog open.
   Switch to another app during overview close and verify focus stays there.
