--!nonstrict
-- AirPods panel: battery, listening mode, adaptive strength and every setting
-- the connected AirPods report. Reads the service's state and sends commands
-- through the shared command key, so it never shells out itself.

local common = require("./lib/common.luau")

local state = noctalia.state.get(common.STATE_KEY) or {}
local strengthDraft = nil -- adaptive strength while the slider is dragged
local showMore = false

local CARD = "surface_container_high"

-- ── small builders ─────────────────────────────────────────────────────────

local function sectionTitle(key)
	return ui.label({
		text = noctalia.tr(key),
		fontSize = 12,
		fontWeight = "semibold",
		color = "on_surface_variant",
	})
end

local function card(children, props)
	local p = { gap = 8, paddingH = 12, paddingV = 10, radius = 14, fill = CARD }
	for k, v in pairs(props or {}) do
		p[k] = v
	end
	return ui.column(p, children)
end

local function caption(name, captionKey)
	local text = noctalia.tr(captionKey)
	if common.isAssumed(state, name) then
		text ..= " " .. noctalia.tr("panel.assumed")
	end
	return text
end

local function toggleRow(name, titleKey, captionKey)
	local value = common.setting(state, name)
	return ui.row({ key = "row-" .. name, align = "center", gap = 12, tooltip = caption(name, captionKey) }, {
		ui.label({ text = noctalia.tr(titleKey), fontSize = 13, color = "on_surface", flexGrow = 1, maxLines = 1 }),
		ui.toggle({
			key = "toggle-" .. name,
			checked = value == true,
			onChange = function(v)
				common.send("set", name, v == "true" and "on" or "off")
			end,
		}),
	})
end

local function selectRow(name, titleKey, values)
	local current = common.setting(state, name)
	local labels, index = {}, 0
	for i, v in ipairs(values) do
		table.insert(labels, noctalia.tr("choice." .. v))
		if v == current then
			index = i - 1
		end
	end
	local tooltip = common.isAssumed(state, name) and noctalia.tr("panel.assumed") or nil
	return ui.row({ key = "row-" .. name, align = "center", gap = 12, tooltip = tooltip }, {
		ui.label({ text = noctalia.tr(titleKey), fontSize = 13, color = "on_surface", flexGrow = 1 }),
		ui.select({
			key = "select-" .. name,
			width = 150,
			controlSize = "sm",
			options = labels,
			selectedIndex = index,
			onChange = function(i)
				local v = values[(tonumber(i) or 0) + 1]
				if v ~= nil then
					common.send("set", name, v)
				end
			end,
		}),
	})
end

-- ── sections ───────────────────────────────────────────────────────────────

local function batteryTile(labelKey, glyph, p, where)
	local level = p and p.level or nil
	-- The case's level from the AirPods' broadcasts, when they've stopped.
	local stale = p ~= nil and p.last_known == true
	local status = ""
	if p and p.charging then
		status = noctalia.tr("battery.charging")
	elseif stale then
		status = noctalia.tr("battery.last_known")
	elseif where == "in" then
		status = noctalia.tr("battery.in_ear")
	elseif where == "case" then
		status = noctalia.tr("battery.in_case")
	elseif where == "out" then
		status = noctalia.tr("battery.out")
	end
	local low = level ~= nil and level <= 20 and not (p and p.charging)
	return ui.column({ flexGrow = 1, gap = 3, paddingV = 8, paddingH = 6, radius = 14, fill = CARD, align = "center" }, {
		ui.row({ gap = 4, align = "center" }, {
			ui.glyph({ name = (p and p.charging) and "bolt" or glyph, size = 14, color = (p and p.charging) and "primary" or "on_surface_variant" }),
			ui.label({ text = noctalia.tr(labelKey), fontSize = 11, color = "on_surface_variant" }),
		}),
		ui.label({
			text = level ~= nil and (tostring(level) .. "%") or "--",
			fontSize = 17,
			fontWeight = "bold",
			color = stale and "on_surface_variant" or (low and "error" or "on_surface"),
		}),
		ui.progress({
			progress = level ~= nil and level / 100 or 0,
			height = 4,
			radius = 2,
			fill = low and "error" or "primary",
		}),
		ui.label({ text = status ~= "" and status or " ", fontSize = 10, color = "on_surface_variant" }),
	})
end

local function batteryTiles()
	local ear = state.ear or {}
	local single = common.pod(state, "single")
	if single then
		return ui.row({ gap = 8 }, { batteryTile("battery.headphones", "headphones", single, nil) })
	end
	return ui.row({ gap = 8 }, {
		batteryTile("battery.left", "device-airpods", common.pod(state, "left"), ear.left),
		batteryTile("battery.right", "device-airpods", common.pod(state, "right"), ear.right),
		batteryTile("battery.case", "device-airpods-case", common.pod(state, "case"), nil),
	})
end

local function batterySection()
	local tiles = batteryTiles()
	if not common.supports(state, "charge_limit") then
		return tiles
	end
	return ui.column({ gap = 8 }, {
		tiles,
		card({ toggleRow("charge_limit", "settings_ui.charge_limit", "settings_ui.charge_limit_caption") }),
	})
end

local function modeTile(mode, current)
	local selected = mode == current
	return ui.column({
		key = "mode-" .. mode,
		flexGrow = 1,
		gap = 4,
		paddingV = 8,
		paddingH = 2,
		radius = 14,
		align = "center",
		fill = selected and "primary" or CARD,
		tooltip = noctalia.tr("mode_hint." .. mode),
		onClick = function()
			if not selected then
				common.send("mode", mode)
			end
		end,
	}, {
		ui.glyph({ name = common.modeGlyph(mode), size = 18, color = selected and "on_primary" or "on_surface" }),
		ui.label({
			text = noctalia.tr("mode_short." .. mode),
			fontSize = 11,
			fontWeight = selected and "semibold" or "normal",
			color = selected and "on_primary" or "on_surface",
			maxLines = 1,
		}),
	})
end

local function listeningSection()
	local current = common.setting(state, "listening_mode")
	local tiles = {}
	for _, m in ipairs(common.availableModes(state)) do
		table.insert(tiles, modeTile(m, current))
	end
	local out = {
		sectionTitle("panel.listening_mode"),
		ui.row({ gap = 6 }, tiles),
	}
	if current == "adaptive" and common.supports(state, "adaptive_strength") then
		local value = strengthDraft or common.setting(state, "adaptive_strength") or 50
		table.insert(out, card({
			ui.row({ align = "center" }, {
				ui.label({ text = noctalia.tr("settings_ui.adaptive_strength"), fontSize = 13, color = "on_surface", flexGrow = 1 }),
				ui.label({ text = tostring(math.floor(value + 0.5)), fontSize = 13, color = "on_surface_variant" }),
			}),
			ui.slider({
				key = "adaptive-strength",
				min = 0,
				max = 100,
				step = 1,
				value = value,
				onChange = function(v)
					strengthDraft = tonumber(v)
					render()
				end,
				onDragEnd = function()
					if strengthDraft ~= nil then
						common.send("set", "adaptive_strength", tostring(math.floor(strengthDraft + 0.5)))
					end
				end,
			}),
			ui.row({}, {
				ui.label({ text = noctalia.tr("settings_ui.adaptive_less"), fontSize = 10, color = "on_surface_variant", flexGrow = 1 }),
				ui.label({ text = noctalia.tr("settings_ui.adaptive_more"), fontSize = 10, color = "on_surface_variant" }),
			}),
		}))
	end
	return ui.column({ gap = 8 }, out)
end

local function cycleTile(mode, cycle)
	local included = false
	for _, m in ipairs(cycle) do
		if m == mode then
			included = true
		end
	end
	return ui.column({
		key = "cycle-" .. mode,
		flexGrow = 1,
		gap = 4,
		paddingV = 6,
		paddingH = 2,
		radius = 10,
		align = "center",
		fill = included and "secondary_container" or "surface_container_highest/0.0",
		border = included and "secondary_container" or "outline_variant",
		borderWidth = 1,
		tooltip = noctalia.tr(included and "panel.cycle_remove" or "panel.cycle_add"),
		onClick = function()
			local nextCycle = {}
			for _, m in ipairs(common.MODES) do
				local isIn = false
				for _, c in ipairs(cycle) do
					if c == m then
						isIn = true
					end
				end
				if m == mode then
					isIn = not isIn
				end
				if isIn then
					table.insert(nextCycle, m)
				end
			end
			if #nextCycle >= 2 then
				common.send("set", "listening_cycle", table.concat(nextCycle, ","))
			end
		end,
	}, {
		ui.glyph({ name = included and "circle-check" or common.modeGlyph(mode), size = 16, color = included and "on_secondary_container" or "on_surface_variant" }),
		ui.label({ text = noctalia.tr("mode_short." .. mode), fontSize = 10, color = included and "on_secondary_container" or "on_surface_variant", maxLines = 1 }),
	})
end

local function controlsSection()
	local rows = {}
	if common.supports(state, "listening_cycle") then
		local cycle = common.setting(state, "listening_cycle") or {}
		local tiles = {}
		for _, m in ipairs(common.availableModes(state)) do
			table.insert(tiles, cycleTile(m, cycle))
		end
		table.insert(rows, ui.column({ gap = 6, tooltip = caption("listening_cycle", "settings_ui.listening_cycle_caption") }, {
			ui.label({ text = noctalia.tr("settings_ui.listening_cycle"), fontSize = 13, color = "on_surface" }),
			ui.row({ gap = 4 }, tiles),
		}))
	end
	if common.supports(state, "volume_swipe") then
		table.insert(rows, toggleRow("volume_swipe", "settings_ui.volume_swipe", "settings_ui.volume_swipe_caption"))
	end
	if common.supports(state, "allow_off") then
		table.insert(rows, toggleRow("allow_off", "settings_ui.allow_off", "settings_ui.allow_off_caption"))
	end
	if common.supports(state, "one_bud_anc") then
		table.insert(rows, toggleRow("one_bud_anc", "settings_ui.one_bud_anc", "settings_ui.one_bud_anc_caption"))
	end
	if #rows == 0 then
		return nil
	end
	return ui.column({ gap = 8 }, { sectionTitle("panel.controls"), card(rows) })
end

local function audioSection()
	local rows = {}
	if common.supports(state, "conversation_awareness") then
		local row = toggleRow("conversation_awareness", "settings_ui.conversation_awareness", "settings_ui.conversation_awareness_caption")
		table.insert(rows, row)
		if state.speaking == true then
			table.insert(rows, ui.row({ gap = 6, align = "center" }, {
				ui.glyph({ name = "messages", size = 14, color = "primary" }),
				ui.label({ text = noctalia.tr("panel.speaking"), fontSize = 11, color = "primary" }),
			}))
		end
	end
	if common.supports(state, "personalized_volume") then
		table.insert(rows, toggleRow("personalized_volume", "settings_ui.personalized_volume", "settings_ui.personalized_volume_caption"))
	end
	if common.supports(state, "sleep_detection") then
		table.insert(rows, toggleRow("sleep_detection", "settings_ui.sleep_detection", "settings_ui.sleep_detection_caption"))
	end
	if common.supports(state, "ear_detection") then
		table.insert(rows, toggleRow("ear_detection", "settings_ui.ear_detection", "settings_ui.ear_detection_caption"))
	end
	if common.supports(state, "in_case_tone") then
		table.insert(rows, toggleRow("in_case_tone", "settings_ui.in_case_tone", "settings_ui.in_case_tone_caption"))
	end
	if common.supports(state, "heart_rate") then
		table.insert(rows, toggleRow("heart_rate", "settings_ui.heart_rate", "settings_ui.heart_rate_caption"))
	end
	if #rows == 0 then
		return nil
	end
	return ui.column({ gap = 8 }, { sectionTitle("panel.audio"), card(rows) })
end

-- Bluetooth audio link (from PipeWire): high-quality A2DP or headset mode, and
-- whether recording is allowed to switch the AirPods into headset mode.
local function audioLinkSection()
	local a = state.audio
	if type(a) ~= "table" then
		return nil
	end
	local titleKey, glyph = "link.off", "volume-off"
	if a.profile == "a2dp" then
		titleKey, glyph = "link.a2dp", "music"
	elseif a.profile == "headset" then
		titleKey, glyph = "link.headset", "headset"
	end
	local title = noctalia.tr(titleKey)
	local codec = common.codecLabel(a.codec)
	if codec ~= nil and (a.profile == "a2dp" or a.profile == "headset") then
		title ..= " · " .. codec
	end
	local status = {
		ui.label({ text = title, fontSize = 13, fontWeight = "semibold", color = "on_surface", maxLines = 1 }),
	}
	if type(a.mic) == "string" and a.mic ~= "" then
		table.insert(status, ui.label({ text = noctalia.tr("link.mic", { name = a.mic }), fontSize = 11, color = "on_surface_variant", maxLines = 1 }))
	end
	local rows = {
		ui.row({ align = "center", gap = 10 }, {
			ui.glyph({ name = glyph, size = 18, color = a.profile == "a2dp" and "primary" or "on_surface_variant" }),
			ui.column({ flexGrow = 1, gap = 1 }, status),
		}),
	}
	for _, entry in ipairs(common.recording(state)) do
		table.insert(rows, ui.row({ gap = 8, align = "center", paddingV = 6, paddingH = 10, radius = 10, fill = "error/0.15" }, {
			ui.glyph({ name = "microphone", size = 14, color = "error" }),
			ui.label({ text = common.recordingText(entry), fontSize = 12, color = "error", flexGrow = 1, maxLines = 1 }),
		}))
	end
	if a.wireplumber == true then
		table.insert(rows, ui.row({ key = "row-keep-quality", align = "center", gap = 12, tooltip = noctalia.tr("link.keep_quality_caption") }, {
			ui.label({ text = noctalia.tr("link.keep_quality"), fontSize = 13, color = "on_surface", flexGrow = 1, maxLines = 1 }),
			ui.toggle({
				key = "toggle-keep-quality",
				checked = a.keep_quality == true,
				onChange = function(v)
					common.send("audio", "keep_quality", v == "true" and "on" or "off")
				end,
			}),
		}))
	end
	return ui.column({ gap = 8 }, { sectionTitle("panel.audio_link"), card(rows) })
end

local function accessibilitySection()
	local rows = {}
	if common.supports(state, "press_speed") then
		table.insert(rows, selectRow("press_speed", "settings_ui.press_speed", { "default", "slower", "slowest" }))
	end
	if common.supports(state, "press_hold_duration") then
		table.insert(rows, selectRow("press_hold_duration", "settings_ui.press_hold_duration", { "default", "shorter", "shortest" }))
	end
	if common.supports(state, "volume_swipe_interval") then
		table.insert(rows, selectRow("volume_swipe_interval", "settings_ui.volume_swipe_interval", { "default", "longer", "longest" }))
	end
	if common.supports(state, "mic_mode") then
		table.insert(rows, selectRow("mic_mode", "settings_ui.mic_mode", { "automatic", "right", "left" }))
	end
	if #rows == 0 then
		return nil
	end
	return ui.column({ gap = 8 }, { sectionTitle("panel.accessibility"), card(rows) })
end

local function moreSection()
	local infoRows = {}
	local function info(key, value)
		if value ~= nil and value ~= "" then
			table.insert(infoRows, ui.row({ gap = 8 }, {
				ui.label({ text = noctalia.tr(key), fontSize = 12, color = "on_surface_variant", width = 90 }),
				ui.label({ text = tostring(value), fontSize = 12, color = "on_surface", flexGrow = 1, maxLines = 1 }),
			}))
		end
	end
	-- The name, editable as in Apple's settings. Keyed by the name, so a
	-- rename from elsewhere refills the field.
	local name = state.name or ""
	table.insert(infoRows, ui.row({ gap = 8, align = "center" }, {
		ui.label({ text = noctalia.tr("about.name"), fontSize = 12, color = "on_surface_variant", width = 90 }),
		ui.input({
			key = "name-" .. name,
			value = name,
			placeholder = noctalia.tr("about.name_placeholder"),
			fontSize = 12,
			controlSize = "sm",
			flexGrow = 1,
			submitOnEnter = true,
			onSubmit = function(v)
				v = noctalia.string.trim(v or "")
				if v ~= "" and v ~= name then
					common.send("rename", v)
				end
			end,
		}),
	}))
	info("about.product", state.product)
	info("about.model", state.model)
	info("about.firmware", state.firmware)
	info("about.serial", state.serial)
	info("about.address", state.address)

	local rows = {}
	local access = accessibilitySection()
	if access ~= nil then
		table.insert(rows, access)
	end
	table.insert(rows, ui.column({ gap = 8 }, { sectionTitle("panel.about"), card(infoRows, { gap = 4 }) }))

	return ui.column({ gap = 10 }, {
		ui.row({
			align = "center",
			onClick = function()
				showMore = not showMore
				render()
			end,
		}, {
			ui.label({ text = noctalia.tr("panel.more"), fontSize = 12, fontWeight = "semibold", color = "on_surface_variant", flexGrow = 1 }),
			ui.glyph({ name = showMore and "chevron-up" or "chevron-down", size = 14, color = "on_surface_variant" }),
		}),
		ui.column({ visible = showMore, gap = 12 }, rows),
	})
end

local function disconnectedBody()
	local s = state.status
	local hintKey = "hint.no_device"
	if state.helper == "missing" then
		hintKey = "hint.no_helper"
	elseif s == "bluetooth_off" then
		hintKey = "hint.bluetooth_off"
	elseif s == "error" then
		hintKey = "hint.error"
	elseif s == "starting" or s == "connecting" then
		hintKey = "hint.connecting"
	end
	local children = {
		ui.glyph({ name = s == "bluetooth_off" and "bluetooth-off" or "device-airpods", size = 40, color = "on_surface_variant" }),
		ui.label({ text = common.statusText(state), fontSize = 15, fontWeight = "semibold", color = "on_surface" }),
		ui.label({ text = noctalia.tr(hintKey), fontSize = 12, color = "on_surface_variant", textAlign = "center", maxLines = 4, maxWidth = 320 }),
	}
	if type(state.error) == "string" and state.error ~= "" then
		table.insert(children, ui.label({ text = state.error, fontSize = 11, color = "error", textAlign = "center", maxLines = 3, maxWidth = 320 }))
	end
	if s == "error" or s == "no_device" then
		table.insert(children, ui.button({
			text = noctalia.tr("panel.retry"),
			glyph = "refresh",
			variant = "outline",
			controlSize = "sm",
			onClick = function()
				common.send("reconnect")
			end,
		}))
	end
	return card(children, { align = "center", padding = 24, gap = 10 })
end

-- ── render ─────────────────────────────────────────────────────────────────

function render()
	local connected = common.isConnected(state)
	local body = {}

	if type(state.commandError) == "string" and state.commandError ~= "" then
		table.insert(body, ui.row({ gap = 6, align = "center", padding = 10, radius = 12, fill = "error/0.15" }, {
			ui.glyph({ name = "alert-circle", size = 16, color = "error" }),
			ui.label({ text = state.commandError, fontSize = 12, color = "error", flexGrow = 1, maxLines = 3 }),
		}))
	end

	if connected then
		table.insert(body, batterySection())
		if common.supports(state, "listening_mode") then
			table.insert(body, listeningSection())
		end
		-- Not ipairs over a literal: a nil section would hide the ones after it.
		local link, audio, controls = audioLinkSection(), audioSection(), controlsSection()
		if link ~= nil then
			table.insert(body, link)
		end
		if audio ~= nil then
			table.insert(body, audio)
		end
		if controls ~= nil then
			table.insert(body, controls)
		end
		table.insert(body, moreSection())
	else
		table.insert(body, disconnectedBody())
	end

	local subtitle = connected and (state.product or "AirPods") or common.statusText(state)
	panel.render(ui.scroll({ flexGrow = 1 }, {
		ui.column({ gap = 12, padding = 12 }, {
			ui.row({ align = "center", gap = 12 }, {
				ui.column({ width = 34, height = 34, radius = 17, fill = connected and "primary_container" or CARD, align = "center", justify = "center" }, {
					ui.glyph({
						name = state.family == "max" and "headphones" or "device-airpods",
						size = 19,
						color = connected and "on_primary_container" or "on_surface_variant",
					}),
				}),
				ui.column({ flexGrow = 1, gap = 2 }, {
					ui.label({ text = connected and (state.name or "AirPods") or noctalia.tr("panel.title"), fontSize = 16, fontWeight = "bold", color = "on_surface", maxLines = 1 }),
					ui.label({ text = subtitle, fontSize = 12, color = "on_surface_variant", maxLines = 1 }),
				}),
				ui.button({ glyph = "x", variant = "ghost", controlSize = "sm", onClick = function() panel.close() end }),
			}),
			ui.column({ gap = 12 }, body),
		}),
	}))
end

noctalia.state.watch(common.STATE_KEY, function(value)
	if type(value) == "table" then
		state = value
		-- Drop the drag draft once the device reports the value we sent.
		if strengthDraft ~= nil and common.setting(state, "adaptive_strength") == math.floor(strengthDraft + 0.5) then
			strengthDraft = nil
		end
		render()
	end
end)

function onOpen(_context)
	state = noctalia.state.get(common.STATE_KEY) or state
	strengthDraft = nil
	render()
end

render()
