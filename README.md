# phoneclip

Scan a QR code, take or choose a photo, and paste it from your Wayland clipboard.

## Install on Arch Linux

For the prebuilt x86-64 binary, install `wl-clipboard` and `libxkbcommon`, then put `phoneclip` from the release archive on your `PATH`. [Releases](https://github.com/Jairik/phoneclip/releases)

You’ll need Rust and a GitHub SSH key with access to the repository.

```sh
# Build and install to ~/.local/bin.
sudo pacman -S --needed base-devel git libxkbcommon wl-clipboard
git clone git@github.com:Jairik/phoneclip.git
cd phoneclip
make install
```

## Use

Run `phoneclip` and scan the QR code. LAN mode uses plain HTTP. For encrypted transfers, run `phoneclip --tailscale` with both devices connected to your tailnet.

For `Super+Shift+P`, use the [Hyprland Lua example](contrib/hyprland/phoneclip.lua) or the [Hyprland config example](contrib/hyprland/phoneclip.conf).

Run `phoneclip --help` for options or `phoneclip doctor` to check your setup.

## Themes

The popup defaults to charcoal. Set `theme = "light"` under `[desktop]` in `~/.config/phoneclip/config.toml` for the light preset. [Example config](config.example.toml)

The Copy link button follows Hyprland's active border color on launch. Set `accent = "#6495ED"` under `[desktop]` to choose your own.

| Charcoal | Light |
| --- | --- |
| ![Charcoal phoneclip popup](docs/screenshots/charcoal.png) | ![Light phoneclip popup](docs/screenshots/light.png) |
