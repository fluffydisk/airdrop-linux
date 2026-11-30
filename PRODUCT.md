# Product roadmap

Airdrop is a Linux workspace for sharing files and clipboard text between devices on the same Tailscale network. The desktop app bundles Tailscale, initiates sign-in from Settings, and provides a workspace link for other devices.

## Current scope

- Linux desktop packages for x86_64 and aarch64.
- File import through the file picker, drag-and-drop, and Ctrl+V. Export files by saving a copy or dropping them into another application.
- Shared clipboard and browser access through the app's tailnet connection.

## TODO

- Build an Android APK with an app-managed Tailscale connection. Open the app, sign in to the tailnet, and send or receive files from the Android interface.
- Build an iOS and iPadOS app with the same in-app sign-in and file sharing. Determine the supported Tailscale integration and iOS network extension entitlements during implementation.
- Share the file transfer and clipboard protocol across the Linux and mobile applications. Verify transfers in both directions on Android, iOS, and Linux.
