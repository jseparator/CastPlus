//!HOOK MAIN
//!BIND HOOKED
//!WHEN HOOKED.w 1920 = HOOKED.h 1080 = * HOOKED.w 2560 = HOOKED.h 1440 = * + HOOKED.w 3840 = HOOKED.h 2160 = * +

vec4 hook() {
    vec2 uv = HOOKED_pos;
    float edge = 3.0 / 64.0;
    float dist = min(uv.x, 1.0 - uv.x);
    if (dist >= edge) return HOOKED_tex(uv);
    float mirror = 2.0 * edge - dist;
    uv.x = uv.x < 0.5 ? mirror : 1.0 - mirror;
    vec4 color = vec4(0.0);
    for (int x = -2; x <= 2; x++) {
        for (int y = -2; y <= 2; y++) {
            vec2 pos = uv + vec2(float(x), float(y)) * HOOKED_pt * 9.0;
            pos.x = clamp(pos.x, edge + HOOKED_pt.x, 1.0 - edge - HOOKED_pt.x);
            color += HOOKED_tex(pos);
        }
    }
    return color / 25.0;
}
