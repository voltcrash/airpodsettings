--!nonstrict
-- Shared by every entry: state keys, labels and small helpers. Entries run in
-- separate VMs, so this holds no state of its own.

local M = {}

M.STATE_KEY = "airpods_state"
M.COMMAND_KEY = "airpods_command"
M.PANEL_ID = "oltt/airpods-control:panel"

-- Display order, matching Apple's picker.
M.MODES = { "off", "transparency", "adaptive", "anc" }

M.MODE_GLYPH = {
	off = "circle-off",
	transparency = "ear",
	adaptive = "sparkles",
	anc = "headphones",
}

function M.modeLabel(mode)
	if mode == nil or mode == "" then
		return noctalia.tr("mode.unknown")
	end
	return noctalia.tr("mode." .. mode)
end

function M.modeGlyph(mode)
	return M.MODE_GLYPH[mode] or "device-airpods"
end

function M.supports(state, name)
	for _, s in ipairs(state.supported or {}) do
		if s == name then
			return true
		end
	end
	return false
end

function M.isAssumed(state, name)
	for _, s in ipairs(state.assumed or {}) do
		if s == name then
			return true
		end
	end
	return false
end

function M.setting(state, name)
	local settings = state.settings or {}
	return settings[name]
end

-- Modes the panel offers: Off needs the "allow off" option, Adaptive needs a
-- device that reports an adaptive strength.
function M.availableModes(state)
	local out = {}
	for _, m in ipairs(M.MODES) do
		if m == "adaptive" and not M.supports(state, "adaptive_strength") then
			continue
		end
		table.insert(out, m)
	end
	return out
end

local function pod(state, name)
	local b = state.battery or {}
	local p = b[name]
	-- last_known: the case's level from broadcasts that have since stopped.
	if type(p) == "table" and (p.available == true or p.last_known == true) and type(p.level) == "number" then
		return p
	end
	return nil
end
M.pod = pod

-- Lowest earbud level (or the headset level), for the bar.
function M.primaryBattery(state)
	local single = pod(state, "single")
	if single then
		return single.level, single.charging == true
	end
	local l, r = pod(state, "left"), pod(state, "right")
	if l and r then
		if l.level <= r.level then
			return l.level, l.charging == true
		end
		return r.level, r.charging == true
	end
	local one = l or r
	if one then
		return one.level, one.charging == true
	end
	return nil, false
end

-- PipeWire codec ids (api.bluez5.codec) -> short labels. Headset codecs carry
-- their sample rate, since that is what makes them sound worse.
M.CODEC_LABEL = {
	sbc = "SBC",
	sbc_xq = "SBC-XQ",
	aac = "AAC",
	aac_eld = "AAC-ELD",
	cvsd = "CVSD · 8 kHz",
	msbc = "mSBC · 16 kHz",
	lc3_a127 = "LC3 · 24 kHz",
	lc3_swb = "LC3-SWB · 32 kHz",
}

function M.codecLabel(codec)
	if type(codec) ~= "string" or codec == "" then
		return nil
	end
	return M.CODEC_LABEL[codec] or string.upper(codec)
end

-- Apps recording from a mic right now (from the helper's PipeWire scan).
function M.recording(state)
	local audio = type(state) == "table" and state.audio or nil
	if type(audio) ~= "table" or type(audio.recording) ~= "table" then
		return {}
	end
	return audio.recording
end

function M.recordingText(entry)
	if type(entry.mic) == "string" and entry.mic ~= "" then
		return noctalia.tr("link.recording", { app = entry.app or "?", mic = entry.mic })
	end
	return noctalia.tr("link.recording_unknown_mic", { app = entry.app or "?" })
end

function M.isConnected(state)
	return type(state) == "table" and state.connected == true
end

function M.statusText(state)
	if type(state) ~= "table" then
		return noctalia.tr("status.starting")
	end
	if state.helper == "missing" then
		return noctalia.tr("status.no_helper")
	end
	local s = state.status or "starting"
	if s == "connected" then
		return noctalia.tr("status.connected")
	end
	if s == "bluetooth_off" then
		return noctalia.tr("status.bluetooth_off")
	end
	if s == "no_device" then
		return noctalia.tr("status.no_device")
	end
	if s == "connecting" then
		return noctalia.tr("status.connecting")
	end
	if s == "error" then
		return noctalia.tr("status.error")
	end
	return noctalia.tr("status.starting")
end

-- Send a command to the service (which owns the helper process).
local seq = 0
function M.send(...)
	seq += 1
	noctalia.state.set(M.COMMAND_KEY, {
		args = { ... },
		nonce = tostring(noctalia.nowMs()) .. "-" .. tostring(seq),
	})
end

return M
