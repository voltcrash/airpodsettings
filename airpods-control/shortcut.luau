--!nonstrict
-- Control-center tile: shows the current listening mode. Click cycles it,
-- right click opens the full panel.

local common = require("./lib/common.luau")

local state = noctalia.state.get(common.STATE_KEY) or {}

local function render()
	local connected = common.isConnected(state)
	local mode = common.setting(state, "listening_mode")
	if connected and mode ~= nil then
		shortcut.setLabel(common.modeLabel(mode))
		shortcut.setIcon(common.modeGlyph(mode))
		shortcut.setActive(mode ~= "off")
	else
		shortcut.setLabel(noctalia.tr("panel.title"))
		shortcut.setIcon("device-airpods")
		shortcut.setActive(false)
	end
	shortcut.setEnabled(connected)
end

noctalia.state.watch(common.STATE_KEY, function(value)
	if type(value) == "table" then
		state = value
		render()
	end
end)

function onClick()
	if common.isConnected(state) then
		common.send("cycle")
	end
end

function onRightClick()
	noctalia.togglePanel(common.PANEL_ID)
end

render()
