local mp = require("mp")
local utils = require("mp.utils")
local view = os.getenv("CASTPLUS_VIDEO_VIEW")
local shader = os.getenv("CASTPLUS_SIDES_SHADER")
local modes = {
    ["trim-sides"] = {"trim-sides", "original", "soft-sides", "auto"},
    ["soft-sides"] = {"soft-sides", "original", "trim-sides", "auto"},
    auto = {"auto", "original", "trim-sides", "soft-sides"},
    compact = {"auto", "original"}
}
local order = modes[view]
local index = 1
local applied_crop
local layout = {margin = 0}
local sampling = false

local function update_crop()
    local width = mp.get_property_number("video-dec-params/w") or mp.get_property_number("width")
    local height = mp.get_property_number("video-dec-params/h") or mp.get_property_number("height")
    if not width or not height then return end
    if layout.w ~= width or layout.h ~= height then
        layout = {w = width, h = height, margin = 0, next_sample = 0}
    end
    local crop = ""
    if order[index] == "auto" and layout.margin > 0 then
        crop = string.format("%dx%d+%d+0", width - 2 * layout.margin, height, layout.margin)
    elseif order[index] == "trim-sides" then
        if width == 3840 and height == 2160 then
            crop = "3480x2160+180+0"
        elseif width == 2560 and height == 1440 then
            crop = "2320x1440+120+0"
        elseif width == 1920 and height == 1080 then
            crop = "1740x1080+90+0"
        end
    end
    if crop ~= applied_crop then
        if mp.set_property("video-crop", crop) then applied_crop = crop end
    end
end

local function visible_rows(frame, x)
    local count = 0
    for row = 0, 63 do
        local y = math.floor(row * (frame.h - 1) / 63)
        local offset = y * frame.stride + x * 4 + 1
        local a, b, c = frame.data:byte(offset, offset + 2)
        if math.max(a, b, c) > 14 then count = count + 1 end
    end
    return count
end

local function detect_margin(frame)
    if type(frame.data) ~= "string" or not frame.w or not frame.h or not frame.stride
        or frame.stride < frame.w * 4 or #frame.data < frame.h * frame.stride then return end
    local w, h = frame.w, frame.h
    local full = w == layout.w
    if h ~= layout.h or w < 8 or (not full and w ~= layout.w - 2 * layout.margin) then return end
    local step = math.max(2, math.floor(h / 360))
    local guard = 3 * step
    if layout.margin > 0 then
        local edge = full and layout.margin or 0
        if visible_rows(frame, edge + 1) > 0 or visible_rows(frame, w - edge - 2) > 0 then return 0 end
    end
    local function border(from, direction)
        for distance = 0, math.floor((w - 0.32 * h) / 2), step do
            local x = from + direction * distance
            if visible_rows(frame, x) > 0 then
                if distance <= guard + step then return 0 end
                local inside = x + direction * 2 * step
                if inside >= 0 and inside < w and visible_rows(frame, inside) >= 5 then
                    return distance
                end
                return
            end
        end
    end
    local left = border(0, 1)
    if not left then return end
    if left == 0 then return full and 0 or nil end
    local right = border(w - 1, -1)
    if not right or math.abs(left - right) > guard then return end
    local distance = math.min(left, right)
    if not full then
        local expected = (layout.margin + guard) * w / layout.w
        if distance <= 2 * guard or math.abs(distance - expected) <= 2 * guard then return end
        return "recheck"
    end
    if distance < 0.025 * w then return 0 end
    return 2 * math.floor((distance - guard) / 2)
end

local function follow_display(stamp, busy)
    if not order or order[index] ~= "auto" or not layout.w or layout.w <= layout.h or sampling
        or not stamp or stamp == layout.sampled or mp.get_time() < layout.next_sample
        or mp.get_property_bool("window-minimized", false) then return end
    local observed = layout
    local previous = layout.margin
    sampling = true
    layout.sampled = stamp
    layout.next_sample = mp.get_time() + (busy and 2 or 1)
    mp.command_native_async({"screenshot-raw", "video", "bgr0"}, function(ok, frame)
        sampling = false
        if observed ~= layout or order[index] ~= "auto" or previous ~= layout.margin then return end
        if not ok or type(frame) ~= "table" then
            layout.next_sample = mp.get_time() + 3
            layout.candidate = nil
            return
        end
        local margin = detect_margin(frame)
        local old = layout.candidate
        layout.candidate = nil
        if not margin then return end
        if margin == "recheck" then
            if old ~= "recheck" then
                layout.candidate = margin
                layout.next_sample = mp.get_time() + 0.5
                return
            end
            margin = 0
        end
        if math.abs(margin - layout.margin) <= 6 then return end
        if margin > 0 then
            if type(old) ~= "number" or math.abs(margin - old) > 6 then
                layout.candidate = margin
                layout.next_sample = mp.get_time() + 0.5
                return
            end
            margin = math.min(margin, old)
        end
        layout.margin = margin
        layout.next_sample = mp.get_time() + (margin == 0 and 0.4 or 1.5)
        update_crop()
    end)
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
    layout = {margin = 0}
    set_view()
end

if order then
    mp.register_event("video-reconfig", update_crop)
    set_view()
    mp.add_forced_key_binding("w", "cast-view", next_view)
    mp.add_forced_key_binding("W", "cast-view-shift", next_view)
end
local function fullscreen()
    mp.commandv("cycle", "fullscreen")
end
mp.add_forced_key_binding("f", "cast-fullscreen", fullscreen)
mp.add_forced_key_binding("F", "cast-fullscreen-shift", fullscreen)
mp.add_forced_key_binding("M", "cast-mute", function() mp.commandv("cycle", "mute") end)

local latency = {active = false, settling = 0, video_until = 0, audio_until = 0,
                 pressure_until = 0, reason = "viewing"}

local function number(key)
    local n = mp.get_property_number(key)
    if n and n == n and math.abs(n) < math.huge then return n end
end

local function sample_video(position, audio_moving, paused)
    local now = mp.get_time()
    local state = mp.get_property_native("demuxer-cache-state") or {}
    local video
    for _, stream in ipairs(state["ts-per-stream"] or {}) do
        if stream.type == "video" then
            video = stream
            break
        end
    end
    local reader = video and video["reader-pts"]
    local edge = video and video["cache-end"]
    local start = mp.get_property_bool("options/rebase-start-time", true) and number("demuxer-start-time") or 0
    local elapsed = latency.sample and now - latency.sample
    local played = position and latency.position and position - latency.position
    local read = reader and latency.reader and reader - latency.reader
    if audio_moving then latency.audio_until = now + 0.75 end
    if paused or not reader or not edge or not played or not read or not elapsed or elapsed > 0.75
        or played < 0 or read < 0 or played > 2 * elapsed + 0.25 or read > 2 * elapsed + 0.25 then
        latency.video_until = 0
    elseif played > 0 and read > 0 then
        latency.video_until = now + 0.55
    end
    latency.sample, latency.position, latency.reader = now, position, reader
    latency.video_cache = video and video["cache-duration"]
    latency.lag = edge and position and math.max(0, edge - start - position)
    latency.has_packets = (state["fw-bytes"] or 0) > 0
    return reader or edge
end

local function drain_cache()
    if not latency.active or latency.target == 0.10 then return end
    local queued = latency.video_cache
    if not queued then return end
    local desired = queued <= 0.25 and 0.10 or math.ceil((queued - 0.12) * 20) / 20
    local target = math.max(0.10, latency.target - 0.15, math.min(latency.target, desired))
    if target == latency.target then return end
    mp.set_property_number("options/cache-secs", target)
    mp.set_property_number("options/demuxer-readahead-secs", target)
    latency.target = target
end

local function target_speed(now, current, drift)
    if not latency.active then return 1, "viewing" end
    if now >= latency.video_until or not latency.has_packets or not latency.lag or not latency.video_cache
        or mp.get_property_bool("pause", false) or mp.get_property_bool("paused-for-cache", false)
        or mp.get_property_bool("seeking", false) then
        return 1, "idle"
    end
    local audio = now < latency.audio_until
    if audio and drift and math.abs(drift) >= 0.15 then return 1, "sync" end
    local backlog = math.min(latency.lag, latency.video_cache)
    if backlog <= (current > 1 and 0.16 or 0.24) then return 1, "live" end
    if now < latency.pressure_until then return 1.03, "render_pressure" end
    if backlog >= 0.85 then return audio and 1.15 or 1.22, "catch_up" end
    if backlog >= 0.40 then return audio and 1.10 or 1.15, "catch_up" end
    return audio and 1.05 or 1.08, "catch_up"
end

local function catch_up(drift)
    if not latency.speed then
        latency.reason = "manual"
        return
    end
    local current = number("speed")
    if not current or math.abs(current - latency.speed) > 0.001 then
        latency.speed = nil
        latency.reason = "manual"
        return
    end
    local speed, reason = target_speed(mp.get_time(), current, drift)
    latency.reason = reason
    if math.abs(current - speed) <= 0.001 then return end
    if mp.set_property_number("speed", speed) then
        latency.speed = speed
    else
        latency.reason = "speed_failed"
    end
end

local function set_interactive(active)
    if active == latency.active then return end
    latency.active = active
    latency.settling = mp.get_time() + 1
    if active then
        latency.cache = number("options/cache-secs") or 0.9
        latency.read = number("options/demuxer-readahead-secs") or 0.9
        latency.speed = number("speed") == 1 and 1 or nil
        latency.target = math.max(latency.cache, latency.read)
        drain_cache()
    else
        mp.set_property_number("options/cache-secs", latency.cache)
        mp.set_property_number("options/demuxer-readahead-secs", latency.read)
        latency.target = nil
    end
    catch_up(number("avsync"))
    io.stdout:write(utils.format_json({event = "mpv_latency", interactive = active}) .. "\n")
    io.stdout:flush()
end

local function interact()
    set_interactive(true)
    if not latency.timer then
        latency.timer = mp.add_timeout(5, function() set_interactive(false) end)
    else
        latency.timer:kill()
        latency.timer:resume()
    end
end

local directions = {"UP", "DOWN", "LEFT", "RIGHT"}

if os.getenv("CASTPLUS_MIRROR_TAP") == "1" then
    local down
    local function sample(centered)
        local d = mp.get_property_native("osd-dimensions")
        if not d or not d.w or not d.h or not d.ml or not d.mr or not d.mt or not d.mb then
            return nil, "no_viewport"
        end
        local vw, vh = d.w - d.ml - d.mr, d.h - d.mt - d.mb
        local x, y
        if centered then
            x, y = d.ml + vw / 2, d.mt + vh / 2
        else
            local m = mp.get_property_native("mouse-pos")
            if not m or not m.x or not m.y then return nil, "no_pointer" end
            x, y = m.x, m.y
        end
        local w = number("video-dec-params/w") or layout.w
        local h = number("video-dec-params/h") or layout.h
        if not w or not h or w ~= layout.w or h ~= layout.h then return nil, "video_unstable" end
        if mp.get_property_bool("pause", false) then return nil, "paused" end
        if (number("video-out-params/rotate") or 0) % 360 ~= 0 then return nil, "rotated" end
        local cw, ch, cx, cy = w, h, 0, 0
        if applied_crop and applied_crop ~= "" then
            local a, b, x, y = applied_crop:match("^(%d+)x(%d+)%+(%d+)%+(%d+)$")
            if not a then return nil, "invalid_crop" end
            cw, ch, cx, cy = tonumber(a), tonumber(b), tonumber(x), tonumber(y)
        end
        local edge = 0
        if order and order[index] == "soft-sides" then
            edge = w * 3 / 64
        elseif layout.margin > 0 then
            edge = layout.margin + 3 * math.max(2, math.floor(h / 360))
        end
        return {x = x, y = y, viewport = {d.ml, d.mt, vw, vh},
                crop = {cx, cy, cw, ch}, video = {w, h}, edge = edge, mode = index}
    end

    local function moved(_, pos)
        if down and pos and pos.x and pos.y and (math.abs(pos.x - down.x) > 5
            or math.abs(pos.y - down.y) > 5) then down.moved = true end
    end

    local enabled = os.getenv("CASTPLUS_CONTROL_ENABLED") ~= "0"
    local title = mp.get_property("options/title", "CastPlus")
    local next_wheel = 0

    local function update_title()
        local state = enabled and "反控已开启" or "反控已关闭"
        mp.set_property("title", title .. "  ·  " .. state .. "  [C]")
    end

    local function toggle_control()
        mp.unobserve_property(moved)
        down = nil
        next_wheel = 0
        enabled = not enabled
        io.stdout:write(utils.format_json({event = "mpv_control", enabled = enabled}) .. "\n")
        io.stdout:flush()
        update_title()
        mp.osd_message(enabled and "Control ON" or "Control OFF", 1.2)
    end

    local function emit(phase, point, reason, moved)
        local message = utils.format_json({event = "mpv_pointer", phase = phase,
            time = mp.get_time(), point = point, blocked = reason, moved = moved or false})
        if message then
            io.stdout:write(message .. "\n")
            io.stdout:flush()
        end
    end

    local function left(e)
        if not enabled or e.event == "repeat" then return end
        mp.unobserve_property(moved)
        local start = down
        down = nil
        if e.event == "up" and not start then return end
        local p, reason
        if not e.is_mouse then reason = "not_mouse"
        elseif e.canceled then reason = "cancelled"
        else p, reason = sample() end
        if e.event == "down" and p then
            down = {x = p.x, y = p.y}
            mp.observe_property("mouse-pos", "native", moved)
        end
        emit(e.event, p, reason, start and start.moved)
        if e.is_mouse and not e.canceled then interact() end
    end

    local function bind_action(key, phase)
        local wheel = phase:match("^wheel_")
        local centered = phase:match("^arrow_")
        local function run()
            if not enabled then
                if phase == "back_esc" then mp.set_property_bool("fullscreen", false) end
                return
            end
            interact()
            if wheel then
                local now = mp.get_time()
                if now < next_wheel then return end
                next_wheel = now + 0.28
            end
            local p, reason
            if down then
                reason = "pointer_busy"
            elseif phase ~= "back_esc" then
                p, reason = sample(centered)
            elseif mp.get_property_bool("pause", false) then
                reason = "paused"
            end
            emit(phase, p, reason)
        end
        mp.add_forced_key_binding(key, "cast-" .. phase, run)
    end

    mp.add_forced_key_binding("c", "cast-control", toggle_control)
    mp.add_forced_key_binding("C", "cast-control-shift", toggle_control)
    mp.add_forced_key_binding("MBTN_LEFT", "cast-left", left, {complex = true})
    for _, key in ipairs(directions) do
        bind_action("WHEEL_" .. key, "wheel_" .. key:lower())
        bind_action(key, "arrow_" .. key:lower())
    end
    bind_action("MBTN_RIGHT", "back_mouse")
    bind_action("ESC", "back_esc")
    mp.register_event("file-loaded", function()
        update_title()
        local left_bound, toggle = false, false
        local wheel, arrows, right, esc = 0, 0, 0, 0
        for _, binding in ipairs(mp.get_property_native("input-bindings") or {}) do
            local cmd = binding.cmd or ""
            if cmd:find("/cast-left", 1, true) then left_bound = true end
            if cmd:find("/cast-control", 1, true) then toggle = true end
            if cmd:find("/cast-wheel_", 1, true) then wheel = wheel + 1 end
            if cmd:find("/cast-arrow_", 1, true) then arrows = arrows + 1 end
            if cmd:find("/cast-back_mouse", 1, true) then right = right + 1 end
            if cmd:find("/cast-back_esc", 1, true) then esc = esc + 1 end
        end
        io.stdout:write(utils.format_json({event = "mpv_pointer_ready", left = left_bound, toggle = toggle,
            wheel = wheel, arrows = arrows, right = right, esc = esc}) .. "\n")
        io.stdout:flush()
    end)
else
    mp.add_key_binding("MBTN_LEFT", "cast-latency-left", interact)
    for _, key in ipairs(directions) do
        mp.add_key_binding("WHEEL_" .. key, "cast-latency-WHEEL_" .. key, interact)
    end
end

local last_audio
local last_position
local last_update
local drift_since
local severe_since
local drift_sign
local next_reload = mp.get_time() + 4
local reload_time
local audio_probe = os.getenv("CASTPLUS_AUDIO_PROBE")
local stereo = {attempts = 0, next_probe = 0, settling_until = 0}
local software_since
local totals = {vo = 0, vd = 0}
local previous = {vo = 0, vd = 0}

local function count_drops(key, name)
    local current = number(name)
    if current then
        local increment = current >= previous[key] and current - previous[key] or current
        totals[key] = totals[key] + increment
        previous[key] = current
    end
    return totals[key]
end

local function reload_output(now)
    drift_since, severe_since = nil, nil
    next_reload = now + 20
    local ok, result = pcall(mp.commandv, "ao-reload")
    return ok and result and "ao_reload" or "ao_reload_failed"
end

local function probe_output()
    local id
    id = mp.command_native_async({
        name = "subprocess",
        args = {audio_probe, "--wait-for-stereo"},
        playback_only = true
    }, function(ok, result)
        if stereo.probe ~= id then return end
        stereo.probe = nil
        local now = mp.get_time()
        if ok and result and result.status == 0 then
            stereo.ready_at = now
        elseif ok and result and result.status == 1 then
            stereo.next_probe = now + 2
        else
            stereo.next_probe = now + 30
            stereo.failed = true
        end
    end)
    stereo.probe = id
end

local function restore_stereo(input, output, moving, paused)
    if not audio_probe then return end
    local now = mp.get_time()
    if input ~= 2 or output ~= 1 or paused then
        if stereo.probe then mp.abort_async_command(stereo.probe) end
        stereo.probe, stereo.ready_at, stereo.since = nil, nil, nil
        if stereo.attempts > 0 and input == 2 and output == 2 and moving then
            stereo.good_since = stereo.good_since or now
            if now - stereo.good_since >= 1 then
                stereo.attempts, stereo.good_since, stereo.unresolved = 0, nil, false
                return "restored"
            end
        else
            stereo.good_since = nil
        end
        return
    end
    stereo.good_since = nil
    if stereo.failed then
        stereo.failed = nil
        return "probe_failed"
    end
    if not moving or now < stereo.settling_until or mp.get_property_bool("seeking", false)
        or mp.get_property_bool("paused-for-cache", false) then
        stereo.since = nil
        return
    end
    stereo.since = stereo.since or now
    if now - stereo.since < 1 or stereo.probe or stereo.unresolved then return end
    if stereo.attempts >= 2 then
        stereo.unresolved = true
        return "unresolved"
    end
    if now < next_reload or now < stereo.next_probe then return end
    if not stereo.ready_at or now - stereo.ready_at > 1 then
        stereo.ready_at = nil
        probe_output()
        return "waiting"
    end
    stereo.ready_at, stereo.since = nil, nil
    stereo.attempts = stereo.attempts + 1
    stereo.settling_until = now + 3
    return reload_output(now)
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
    if paused or now < latency.settling or now < stereo.settling_until or not advancing or not drift or math.abs(drift) < threshold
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
    reload_time = now
    return reload_output(now)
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
    local stamp = sample_video(position, moving, paused)
    local drops = count_drops("vo", "frame-drop-count") + count_drops("vd", "decoder-frame-drop-count")
    if latency.drops and drops - latency.drops >= 2 then
        latency.pressure_until = mp.get_time() + 1
    end
    latency.drops = drops
    if width and height and not paused and mp.get_time() >= latency.pressure_until then
        follow_display(stamp, latency.active)
    end
    if not paused then drain_cache() end
    if latency.active or (latency.speed and latency.speed > 1) then catch_up(drift) end
    local input_channels = number("audio-params/channel-count")
    local output_channels = number("audio-out-params/channel-count")
    local input_rate = number("audio-params/samplerate")
    local output_rate = number("audio-out-params/samplerate")
    local audio_track
    for _, track in ipairs(mp.get_property_native("track-list") or {}) do
        if track.type == "audio" then
            audio_track = track
            break
        end
    end
    local stereo_action = restore_stereo(input_channels, output_channels, moving, paused)
    local action = sync_audio(drift, audio, position, paused)
    last_audio = audio
    local meter = mp.get_property_native("af-metadata/meter")
    local peak = type(meter) == "table" and meter["lavfi.astats.Overall.Peak_level"] or nil
    local message = utils.format_json({
        event = "mpv_status",
        viewMode = order and order[index],
        crop = applied_crop,
        audioTrack = audio_track and audio_track.id,
        audioSelected = audio_track ~= nil and audio_track.selected == true,
        cacheTarget = number("options/cache-secs"),
        readTarget = number("options/demuxer-readahead-secs"),
        playbackSpeed = number("speed"),
        catchReason = latency.reason,
        videoCacheMs = latency.video_cache and math.floor(latency.video_cache * 1000),
        videoLagMs = latency.lag and math.floor(latency.lag * 1000),
        latencySettling = mp.get_time() < latency.settling,
        decoder = decoder,
        audioRate = input_rate,
        audioChannels = input_channels,
        outputRate = output_rate,
        outputChannels = output_channels,
        stereoAction = stereo_action,
        width = width,
        height = height,
        time = position,
        cacheMs = buffered and math.floor(buffered * 1000),
        drift = drift,
        clockDiff = audio and position and audio - position,
        syncAction = action,
        drops = drops,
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
