--!nonstrict
-- AirPods service. Owns the bin/airpodsd helper: starts it with runStream,
-- republishes every state line it prints, restarts it if it goes quiet, and
-- runs the client side of every command so the UI entries never shell out.
-- Also does the host-side niceties: pause media when an AirPod comes out, a
-- low-battery notification, and an OSD when the listening mode is cycled.

local common = require("./lib/common.luau")

local HEARTBEAT_TIMEOUT_MS = 35000
local ERROR_SHOW_MS = 5000
local LOW_BATTERY = 15
local LOW_BATTERY_RESET = 25

local helper = (noctalia.pluginDir() or ".") .. "/bin/airpodsd"

local state = { status = "starting", connected = false, helper = "starting" }
local lastLineMs = 0
local commandError = ""
local commandErrorUntil = 0

-- Ear auto-pause bookkeeping.
local prevInEar = nil
local pausedPlayer = nil -- busName of the player we paused
local inEarAtPause = 0

local lowAlerted = false
local alertAddress = nil -- pair the alert latch belongs to

local function shellQuote(s)
	return "'" .. string.gsub(s, "'", "'\\''") .. "'"
end

local function publish()
	local out = table.clone(state)
	if commandError ~= "" and noctalia.nowMs() < commandErrorUntil then
		out.commandError = commandError
	end
	noctalia.state.set(common.STATE_KEY, out)
end

-- Address the MPRIS player directly, so a switch of the active player
-- between the check and the command cannot redirect it.
local function media(busName, method)
	noctalia.runAsync({
		"busctl", "--user", "call", busName,
		"/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player", method,
	})
end

local function countInEar(s)
	if type(s.ear) ~= "table" then
		return nil
	end
	local n = 0
	for _, where in pairs(s.ear) do
		if where == "in" then
			n += 1
		end
	end
	return n
end

local function handleEar(s)
	local inEar = countInEar(s)
	if inEar == nil or not s.connected then
		prevInEar = nil
		pausedPlayer = nil
		return
	end
	if prevInEar ~= nil and noctalia.getConfig("pause_on_removal") ~= false then
		if inEar < prevInEar then
			local player = noctalia.mediaPlayer()
			if player ~= nil and player.status == "Playing" then
				media(player.busName, "Pause")
				pausedPlayer = player.busName
				inEarAtPause = prevInEar
			end
		elseif inEar > prevInEar and pausedPlayer ~= nil and inEar >= inEarAtPause then
			-- Resume only the player we paused, and only if it is still paused.
			local player = noctalia.mediaPlayer()
			if player ~= nil and player.busName == pausedPlayer and player.status == "Paused" then
				media(pausedPlayer, "Play")
			end
			pausedPlayer = nil
		end
	end
	prevInEar = inEar
end

local function handleBattery(s)
	if noctalia.getConfig("low_battery_alert") == false or not s.connected then
		return
	end
	if s.address ~= alertAddress then
		alertAddress = s.address
		lowAlerted = false
	end
	-- Lowest discharging bud (or headset): a charging bud must not hide a draining one.
	local level = nil
	for _, name in ipairs({ "left", "right", "single" }) do
		local p = common.pod(s, name)
		if p ~= nil and p.charging ~= true and (level == nil or p.level < level) then
			level = p.level
		end
	end
	if level == nil then
		return -- no reading (or all charging): keep the alert latch as it is
	end
	if level >= LOW_BATTERY_RESET then
		lowAlerted = false
	elseif level <= LOW_BATTERY and not lowAlerted then
		lowAlerted = true
		noctalia.notify(
			noctalia.tr("notify.low_battery_title"),
			noctalia.tr("notify.low_battery_body", { name = s.name or "AirPods", level = level })
		)
	end
end

local function onLine(line)
	local event = noctalia.json.decode(line)
	if type(event) ~= "table" or event.type ~= "state" then
		return
	end
	lastLineMs = noctalia.nowMs()
	-- The bin/airpodsd wrapper reports "missing" when there's no helper for this CPU.
	if event.helper ~= "missing" then
		event.helper = "ok"
	end
	handleEar(event)
	handleBattery(event)
	state = event
	publish()
end

local function configuredAddress()
	local address = noctalia.getConfig("device_address")
	return type(address) == "string" and noctalia.string.trim(address) or ""
end
local runningAddress = configuredAddress()

local function startHelper()
	local cmd = "exec " .. shellQuote(helper) .. " daemon"
	runningAddress = configuredAddress()
	if runningAddress ~= "" then
		cmd ..= " --address " .. shellQuote(runningAddress)
	end
	lastLineMs = noctalia.nowMs()
	if not noctalia.runStream(cmd, onLine) then
		state = { status = "error", connected = false, helper = "failed" }
		publish()
	end
end

local function showModeOsd(mode)
	if noctalia.getConfig("osd_on_mode_change") == false or mode == nil or mode == "" then
		return
	end
	noctalia.osd.show(common.modeGlyph(mode), common.modeLabel(mode), { inactive = mode == "off" })
end

-- args: the airpodsd client argv, e.g. { "set", "conversation_awareness", "on" }.
local function run(args, osd)
	local argv = { helper }
	for _, a in ipairs(args) do
		table.insert(argv, tostring(a))
	end
	noctalia.runAsync(argv, function(result)
		if result.exitCode ~= 0 then
			local msg = noctalia.string.trim(result.stderr or "")
			if msg == "" then
				msg = noctalia.tr("errors.command_failed")
			end
			commandError = msg
			commandErrorUntil = noctalia.nowMs() + ERROR_SHOW_MS
			publish()
			return
		end
		if osd then
			showModeOsd(noctalia.string.trim(result.stdout or ""))
		end
	end, 10000)
end

noctalia.state.watch(common.COMMAND_KEY, function(cmd)
	if type(cmd) ~= "table" or type(cmd.args) ~= "table" or #cmd.args == 0 then
		return
	end
	local verb = cmd.args[1]
	run(cmd.args, verb == "cycle" or verb == "mode")
end)

-- IPC, for keybinds:
--   noctalia msg plugin oltt/airpods-control:service all cycle
--   noctalia msg plugin oltt/airpods-control:service all mode anc
--   noctalia msg plugin oltt/airpods-control:service all set conversation_awareness on
--   noctalia msg plugin oltt/airpods-control:service all audio keep_quality on
--   noctalia msg plugin oltt/airpods-control:service all audio profile headset
--   noctalia msg plugin oltt/airpods-control:service all rename Desk Pods
function onIpc(event, payload)
	local args = { event }
	if type(payload) == "string" and payload ~= "" then
		for word in string.gmatch(payload, "%S+") do
			table.insert(args, word)
		end
	end
	if event == "rename" then
		-- One argument, so the helper keeps the spacing.
		run({ "rename", noctalia.string.trim(type(payload) == "string" and payload or "") }, false)
	elseif event == "cycle" or event == "mode" or event == "set" or event == "reconnect" or event == "audio" then
		run(args, event == "cycle" or event == "mode")
	elseif event == "toggle-panel" then
		noctalia.togglePanel(common.PANEL_ID)
	end
end

function onConfigChanged()
	-- A new helper takes over the control socket from the old one.
	if configuredAddress() ~= runningAddress then
		startHelper()
	end
end

noctalia.setUpdateInterval(2000)

function update()
	local now = noctalia.nowMs()
	if state.helper ~= "missing" and now - lastLineMs > HEARTBEAT_TIMEOUT_MS then
		state = { status = "starting", connected = false, helper = "restarting" }
		publish()
		startHelper()
	end
	if commandError ~= "" and now >= commandErrorUntil then
		commandError = ""
		publish()
	end
end

publish()
startHelper()
