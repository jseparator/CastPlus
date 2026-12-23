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

local function set_view()
    if not order then return end
    local mode = order[index]
    mp.set_property("video-crop", mode == "trim-sides" and "1740x1080+90+0" or "")
    mp.set_property("glsl-shaders", mode == "soft-sides" and shader or "")
end

local function next_view()
    if not order then return end
    index = index % #order + 1
    set_view()
end

if order then
    set_view()
    mp.add_forced_key_binding("w", "cast-view", next_view)
    mp.add_forced_key_binding("W", "cast-view-shift", next_view)
end
mp.add_forced_key_binding("F", "cast-fullscreen", function() mp.commandv("cycle", "fullscreen") end)
mp.add_forced_key_binding("M", "cast-mute", function() mp.commandv("cycle", "mute") end)

local last_audio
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
    local moving = audio ~= nil and audio ~= last_audio and not paused
    last_audio = audio
    local meter = mp.get_property_native("af-metadata/meter")
    local peak = type(meter) == "table" and meter["lavfi.astats.Overall.Peak_level"] or nil
    local message = utils.format_json({
        event = "mpv_status",
        decoder = decoder,
        width = width,
        height = height,
        time = number("time-pos"),
        drift = number("avsync"),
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
