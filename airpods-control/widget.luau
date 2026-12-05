--!nonstrict
-- Bar widget: AirPods glyph plus the lowest earbud battery (and optionally the
-- listening mode). Left click opens the panel, right click cycles the mode;
-- both come from [widget.actions] in the manifest.

local common = require("./lib/common.luau")

local state = noctalia.state.get(common.STATE_KEY) or {}

local function glyphFor(s)
	if s.family == "max" then
		return "headphones"
	end
	return "device-airpods"
end

local function render()
	local connected = common.isConnected(state)
	if noctalia.getConfig("hide_when_disconnected") == true then
		barWidget.setVisible(connected)
	else
		barWidget.setVisible(true)
	end

	local level, charging = common.primaryBattery(state)
	local mode = common.setting(state, "listening_mode")

	local glyphColor = nil
	if connected and charging then
		glyphColor = "primary"
	elseif connected and level ~= nil and level <= 20 then
		glyphColor = "error"
	end

	local children = {
		ui.glyph({ name = glyphFor(state), color = glyphColor, opacity = connected and 1 or 0.45 }),
	}
	if connected and noctalia.getConfig("show_mode") == true and mode ~= nil then
		table.insert(children, ui.glyph({ name = common.modeGlyph(mode), opacity = 0.85 }))
	end
	local recording = connected and common.recording(state) or {}
	if #recording > 0 then
		table.insert(children, ui.glyph({ name = "microphone", color = "error" }))
	end
	if connected and noctalia.getConfig("show_battery") ~= false and level ~= nil then
		table.insert(children, ui.label({ text = tostring(level) .. "%" }))
	end

	local container = barWidget.isVertical() and ui.column or ui.row
	barWidget.render(container({ gap = 4, align = "center" }, children))

	if not connected then
		barWidget.setTooltip(common.statusText(state))
		return
	end
	local rows = {}
	local function batteryRow(key, name)
		local p = common.pod(state, name)
		if p then
			local text = tostring(p.level) .. "%"
			if p.charging then
				text ..= " ⚡"
			end
			if p.last_known == true then
				text ..= " · " .. noctalia.tr("battery.last_known")
			end
			table.insert(rows, { key = noctalia.tr(key), value = text })
		end
	end
	batteryRow("battery.left", "left")
	batteryRow("battery.right", "right")
	batteryRow("battery.case", "case")
	batteryRow("battery.headphones", "single")
	if mode ~= nil then
		table.insert(rows, { key = noctalia.tr("panel.listening_mode"), value = common.modeLabel(mode) })
	end
	for _, entry in ipairs(recording) do
		table.insert(rows, { key = noctalia.tr("link.recording_short"), value = common.recordingText(entry) })
	end
	local ca = common.setting(state, "conversation_awareness")
	if ca ~= nil then
		table.insert(rows, {
			key = noctalia.tr("settings_ui.conversation_awareness"),
			value = noctalia.tr(ca and "common.on" or "common.off"),
		})
	end
	barWidget.setTooltip({ { key = state.name or "AirPods", value = "" }, table.unpack(rows) })
end

noctalia.state.watch(common.STATE_KEY, function(value)
	if type(value) == "table" then
		state = value
		render()
	end
end)

render()
