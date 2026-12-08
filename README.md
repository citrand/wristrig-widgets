# WristRig Official Widgets

Independent repository for official [WristRig](../wristrig) Managed Widgets.

## Widgets

- `keyboard/` — Floating QWERTY virtual keyboard supporting both PC direct input (`SendInput`) and VRChat OSC (`/chatbox/input`), with English and Japanese (Romaji-to-Hiragana) modes and Unified Settings integration.

## Build & Deploy to WristRig

```powershell
# Build all widgets and deploy to C:\Dev\wristrig\widgets\
.\deploy.ps1

# Also create distributable zip packages in dist\
.\deploy.ps1 -PackageZip
```
