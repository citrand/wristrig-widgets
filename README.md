# WristRig Official Widgets

Independent repository for official [WristRig](../wristrig) Managed Widgets.

## Widgets

- `desktop/` — Desktop 3.1 adds a web address field typed with the Keyboard app (WristRig 0.1.14 or newer) for creating PWAs and a browser setting that defaults to the Windows default browser.
- `keyboard/` — Floating QWERTY virtual keyboard supporting both PC direct input (`SendInput`) and VRChat OSC (`/chatbox/input`), with English and Japanese (Romaji-to-Hiragana) modes and Unified Settings integration.
- `notify/` — Desktop notification bridge. Reads the toasts of other Windows apps and shows them as WristRig notification pop-ups. Runs in the background and has no screen; `wristrig-notify.exe --probe` reports whether Windows grants access.
- `alarm/` — Alarms (once, daily, weekdays) and a countdown timer. Rings with a WristRig notification and a looping Windows alarm sound; alarms are kept in `%APPDATA%\WristRig\alarm\alarms.json`.

## Build & Deploy to WristRig

```powershell
# Build all widgets and deploy to C:\Dev\wristrig\widgets\
.\deploy.ps1

# Also create distributable zip packages in dist\
.\deploy.ps1 -PackageZip
```
