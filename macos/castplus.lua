local mp = require("mp")
local utils = require("mp.utils")
local view = os.getenv("CASTPLUS_VIDEO_VIEW")
local shader = os.getenv("CASTPLUS_SIDES_SHADER")
local modes = {
    ["trim-sides"] = {"trim-sides", "original", "soft-sides"},
    ["soft-sides"] = {"soft-sides", "original", "trim-sides"},
    original = {"original", "trim-sides", "soft-sides"}
}
local order = modes[view]
local index = 1
local applied_crop

local function update_crop()
    local width = mp.get_property_number("video-dec-params/w") or mp.get_property_number("width")
    local height = mp.get_property_number("video-dec-params/h") or mp.get_property_number("height")
    if not width or not height then return end
    local crop = ""
    if order[index] == "trim-sides" then
        if width == 3840 and height == 2160 then
            crop = "3480x2160+180+0"
        elseif width == 2560 and height == 1440 then
            crop = "2320x1440+120+0"
        elseif width == 1920 and height == 1080 then
            crop = "1740x1080+90+0"
        end
    end
    if crop ~= applied_crop then
        applied_crop = crop
        mp.set_property("video-crop", crop)
    end
end

local function set_view()
    if not order then return end
    local mode = order[index]
    update_crop()
    mp.set_property("glsl-shaders", mode == "soft-sides" and shader or "")
end

local function next_view()
    if not order then return end
    index = index % #order + 1
    set_view()
end

if order then
    mp.register_event("video-reconfig", update_crop)
    set_view()
    mp.add_forced_key_binding("w", "cast-view", next_view)
    mp.add_forced_key_binding("W", "cast-view-shift", next_view)
end
mp.add_forced_key_binding("F", "cast-fullscreen", function() mp.commandv("cycle", "fullscreen") end)
mp.add_forced_key_binding("M", "cast-mute", function() mp.commandv("cycle", "mute") end)

local last_audio
local last_position
local last_update
local drift_since
local severe_since
local drift_sign
local next_reload = mp.get_time() + 4
local reload_time
local software_since
local totals = {vo = 0, vd = 0}
local previous = {vo = 0, vd = 0}

local function number(key)
    local n = mp.get_property_number(key)
    if n and n == n and math.abs(n) < math.huge then return n end
end

local function count_drops(key, name)
    local current = number(name)
    if current then
        local increment = current >= previous[key] and current - previous[key] or current
        totals[key] = totals[key] + increment
        previous[key] = current
    end
    return totals[key]
end

local function sync_audio(drift, audio, position, paused)
    local now = mp.get_time()
    local advancing = audio and last_audio and audio > last_audio
        and position and last_position and position > last_position
        and last_update and now - last_update < 0.75
    last_update = now
    last_position = position
    if reload_time and now - reload_time >= 12 then
        reload_time = nil
    end
    local settling = reload_time and now - reload_time < 2
    local threshold = reload_time and 0.50 or 0.25
    if paused or not advancing or not drift or math.abs(drift) < threshold
        or settling or (not reload_time and now < next_reload)
        or mp.get_property_bool("seeking", false)
        or mp.get_property_bool("paused-for-cache", false) then
        drift_since = nil
        return
    end
    local sign = drift > 0
    if not drift_since or drift_sign ~= sign then
        drift_since = now
        drift_sign = sign
        severe_since = nil
    end
    severe_since = math.abs(drift) >= 0.65 and (severe_since or now) or nil
    local duration = now - drift_since
    if reload_time then
        if duration < 5 then return end
        reload_time = nil
        drift_since = nil
        return "persistent"
    end
    if duration < 3 and (not severe_since or now - severe_since < 1.5) then return end
    drift_since = nil
    next_reload = now + 20
    reload_time = now
    local ok, result = pcall(mp.commandv, "ao-reload")
    return ok and result and "ao_reload" or "ao_reload_failed"
end

local function update()
    local decoder = mp.get_property("hwdec-current")
    local width = number("video-dec-params/w") or number("width")
    local height = number("video-dec-params/h") or number("height")
    local paused = mp.get_property_bool("pause", false)
    if decoder == "no" and width and not paused then
        software_since = software_since or mp.get_time()
        if mp.get_time() - software_since > 2 then
            mp.commandv("quit", "42")
            return
        end
    else
        software_since = nil
    end
    local audio = number("audio-pts")
    local position = number("time-pos")
    local drift = number("avsync")
    local buffered = number("demuxer-cache-duration")
    local moving = audio ~= nil and audio ~= last_audio and not paused
    local action = sync_audio(drift, audio, position, paused)
    last_audio = audio
    local meter = mp.get_property_native("af-metadata/meter")
    local peak = type(meter) == "table" and meter["lavfi.astats.Overall.Peak_level"] or nil
    local message = utils.format_json({
        event = "mpv_status",
        decoder = decoder,
        width = width,
        height = height,
        time = position,
        cacheMs = buffered and math.floor(buffered * 1000),
        drift = drift,
        clockDiff = audio and position and audio - position,
        syncAction = action,
        drops = count_drops("vo", "frame-drop-count") + count_drops("vd", "decoder-frame-drop-count"),
        audioMoving = moving,
        peak = moving and peak or nil,
        paused = paused
    })
    if message then
        io.stdout:write(message .. "\n")
        io.stdout:flush()
    end
end

mp.add_periodic_timer(0.25, update)
