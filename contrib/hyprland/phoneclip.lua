-- phoneclip for Hyprland Lua configs (Hyprland 0.57+).
-- Add `require("phoneclip")` to hyprland.lua after copying this file next to it,
-- or paste the contents into your keybindings / window-rules files.

hl.bind("SUPER + SHIFT + P", hl.dsp.exec_cmd("phoneclip"))

hl.window_rule({
	name = "phoneclip",
	match = { class = "^phoneclip$" },
	float = true, -- the window requests a fixed size, so it floats anyway
	center = true,
	pin = true, -- visible on every workspace, above tiled windows
	stay_focused = true, -- keeps Esc working until the session ends
})
