// Orbit topology renderer.
//
// One pipeline, one draw call: every visual (glass discs, gauges, orbit tracks,
// service beads, edges, traffic pulses) is an instanced quad whose fragment is an
// analytic SDF. Output is premultiplied alpha blended "over" (ONE, ONE_MINUS_SRC_ALPHA),
// so instance order is paint order: background first, labels-adjacent detail last.
//
// Loaded at runtime (MTLDevice.makeLibrary(source:)) from the package bundle so the
// same file works in `swift build`, Xcode apps and extensions.

#include <metal_stdlib>
using namespace metal;

// Must match `TopologyInstance` in TopologyRenderer.swift (48 bytes).
struct Instance {
    float2 a;        // center (circles) or segment start (lines), world units
    float2 b;        // segment end (lines) / unused
    float4 color;    // RGB + alpha (straight, not premultiplied)
    float4 params;   // x: radius / half width, y: kind, z,w: kind-specific
};

// Must match `TopologyUniforms` (48 bytes).
struct Uniforms {
    float2 viewSize;     // points
    float2 camera;       // world point at view center
    float  zoom;         // points per world unit
    float  time;         // seconds
    float  motion;       // 1 = animate, 0 = Reduce Motion
    float  pad0;
    float2 parallax;     // unused (kept for layout stability)
    float2 pad1;
};

enum Kind : int {
    kDisc = 0,        // node glass disc + contact shadow + selection halo; z = selected, w = online
    kArc = 1,         // gauge ring; z = fraction 0…1, w = ring thickness (fraction of r)
    kBead = 2,        // service glass bead; z = state (0 run, 1 starting, 2 stopped, 3 failed, 4 unknown), w = selected
    kPulse = 3,       // traffic pulse travelling along an edge
    kVignette = 4,    // large soft background light
    kLine = 5,        // edge hairline; z = intensity
    kTrack = 6,       // orbit track hairline; z = half width (fraction of r)
    kTrackGlow = 7,   // lit stretch of a track under a bead; z = angle (rad), w = half width (fraction of r)
    kDot = 8,         // status badge (dark outline + colored core); w = pulse amount
    kHalo = 9,        // soft colored glow
};

struct VOut {
    float4 position [[position]];
    float2 local;     // quad-local coordinates (units depend on kind)
    float4 color;
    float4 params;
    float  extent;    // half size of quad in local units
};

constant float2 corners[6] = {
    float2(-1, -1), float2(1, -1), float2(-1, 1),
    float2(-1, 1),  float2(1, -1), float2(1, 1)
};

static inline float2 toClip(float2 world, constant Uniforms& u) {
    float2 p = (world - u.camera) * u.zoom;          // points from center
    return float2(p.x / (u.viewSize.x * 0.5), -p.y / (u.viewSize.y * 0.5));
}

static inline float quadScale(int kind) {
    switch (kind) {
        case kDisc: return 1.6;       // room for shadow + halo
        case kArc: return 1.15;
        case kBead: return 1.7;
        case kTrack: return 1.04;
        case kTrackGlow: return 1.08;
        case kDot: return 1.2;
        default: return 1.0;
    }
}

vertex VOut topology_vertex(uint vid [[vertex_id]],
                            uint iid [[instance_id]],
                            constant Instance* instances [[buffer(0)]],
                            constant Uniforms& u [[buffer(1)]]) {
    Instance inst = instances[iid];
    int kind = int(inst.params.y);
    float2 c = corners[vid];
    VOut o;
    o.color = inst.color;
    o.params = inst.params;

    if (kind == kLine) {
        // Oriented quad around segment a→b, a little wider than the line for antialiasing.
        float2 d = inst.b - inst.a;
        float len = max(length(d), 1e-4);
        float2 dir = d / len;
        float2 nrm = float2(-dir.y, dir.x);
        float hw = inst.params.x * 3.0;
        float2 mid = (inst.a + inst.b) * 0.5;
        float2 world = mid + dir * (c.x * (len * 0.5 + hw)) + nrm * (c.y * hw);
        o.position = float4(toClip(world, u), 0, 1);
        o.local = float2(c.x * (len * 0.5 + hw), c.y * 3.0);  // y in units of half width
        o.extent = len * 0.5;
        return o;
    }

    float s = quadScale(kind);
    float r = inst.params.x * s;
    float2 world = inst.a + c * r;
    o.position = float4(toClip(world, u), 0, 1);
    o.local = c * s;           // in units of the instance radius
    o.extent = s;
    return o;
}

static inline float4 premul(float3 rgb, float a) { return float4(rgb * a, a); }
/// Premultiplied `top` over premultiplied `bottom`.
static inline float4 over(float4 top, float4 bottom) { return top + bottom * (1.0 - top.a); }

/// Shaded glass: lit from the top-left, darker toward the rim.
static inline float3 glass(float2 local, float3 hi, float3 mid, float3 lo) {
    float g = clamp(length(local - float2(-0.32, -0.45)) / 1.45, 0.0, 1.0);
    return g < 0.55 ? mix(hi, mid, g / 0.55) : mix(mid, lo, (g - 0.55) / 0.45);
}

/// A 1-point rim just inside the edge that fades from the top down.
static inline float rimLight(float d, float aa, float2 local, float top, float bottom) {
    float line = 1.0 - smoothstep(0.0, aa * 1.6, abs(d - (1.0 - aa * 1.2)));
    return line * mix(top, bottom, clamp((local.y + 1.0) * 0.5, 0.0, 1.0));
}

fragment float4 topology_fragment(VOut in [[stage_in]], constant Uniforms& u [[buffer(1)]]) {
    int kind = int(in.params.y);
    float3 rgb = in.color.rgb;
    float alpha = in.color.a;
    float d = length(in.local);          // distance in radius units (circle kinds)
    float aa = fwidth(d) + 1e-4;         // ~one pixel in radius units
    float edgeFade = 1.0 - smoothstep(in.extent * 0.8, in.extent * 0.99, d);

    switch (kind) {
    case kDisc: {
        float selected = in.params.z;
        float online = in.params.w;
        float core = 1.0 - smoothstep(1.0 - aa, 1.0, d);
        float3 hi = mix(float3(0.227, 0.247, 0.322), float3(0.290, 0.322, 0.439), selected);
        float3 mid = mix(float3(0.114, 0.125, 0.188), float3(0.137, 0.157, 0.259), selected);
        float3 lo = mix(float3(0.078, 0.086, 0.122), float3(0.086, 0.098, 0.153), selected);
        float3 base = glass(in.local, hi, mid, lo);
        base = mix(float3(dot(base, float3(0.333))), base, 0.35 + 0.65 * online) * (0.7 + 0.3 * online);
        float rim = rimLight(d, aa, in.local, 0.38, 0.03) * (0.6 + 0.4 * online);
        float4 inside = float4(mix(base, float3(1.0), rim), 1.0);
        // Outside: contact shadow, then a soft accent halo when selected.
        float sd = length(in.local - float2(0.0, 0.05));
        float shadow = 0.55 * exp(-max(sd - 0.98, 0.0) * 9.0);
        float halo = selected * 0.22 * exp(-max(d - 1.0, 0.0) * 2.6) * edgeFade;
        float4 outside = over(premul(rgb, halo), float4(0, 0, 0, shadow * edgeFade));
        float4 o = inside * core + outside * (1.0 - core);
        return o * alpha;
    }
    case kArc: {
        float frac = clamp(in.params.z, 0.0, 1.0);
        float half_ = in.params.w * 0.5;
        float ring = 1.0 - smoothstep(half_ - aa, half_, abs(d - 1.0));
        // Angle clockwise from 12 o'clock, 0…1.
        float ang = atan2(in.local.x, -in.local.y);
        float t = (ang < 0.0 ? ang + 2.0 * M_PI_F : ang) / (2.0 * M_PI_F);
        float edge = fwidth(t) + 1e-4;
        float on = (1.0 - smoothstep(frac - edge, frac, t)) * ring;
        // Round caps at both ends of the lit stretch.
        float2 p1 = float2(sin(frac * 2.0 * M_PI_F), -cos(frac * 2.0 * M_PI_F));
        float caps = max(1.0 - smoothstep(half_ - aa, half_, length(in.local - float2(0, -1))),
                         1.0 - smoothstep(half_ - aa, half_, length(in.local - p1)));
        float lit = frac > 0.004 ? max(on, caps) : 0.0;
        float4 track = float4(float3(1.0) * 0.07 * ring, 0.07 * ring);
        return over(premul(rgb, lit), track) * alpha;
    }
    case kBead: {
        int state = int(in.params.z + 0.5);
        float selected = in.params.w;
        float core = 1.0 - smoothstep(1.0 - aa, 1.0, d);
        float3 base = glass(in.local, float3(0.271, 0.294, 0.376), float3(0.133, 0.149, 0.227), float3(0.090, 0.102, 0.149));
        float rimTop = state == 3 ? 0.0 : 0.36;
        float rim = rimLight(d, aa, in.local, rimTop, 0.04);
        float3 col = mix(base, float3(1.0), rim);
        if (state == 3) {
            // Failed: a coral outline all the way round.
            float line = 1.0 - smoothstep(0.0, aa * 1.6, abs(d - (1.0 - aa * 1.2)));
            col = mix(col, rgb, line * 0.85);
        }
        float body = state == 2 ? 0.55 : 1.0;
        float4 inside = float4(col * body, body);
        float sd = length(in.local - float2(0.0, 0.12));
        float shadow = 0.5 * exp(-max(sd - 0.95, 0.0) * 5.0) * edgeFade;
        // Selection: a thin accent ring floating just outside the bead.
        float ringSel = selected * (1.0 - smoothstep(0.0, aa * 1.5, abs(d - 1.32)));
        float4 outside = over(premul(float3(0.62, 0.71, 1.0), ringSel), float4(0, 0, 0, shadow));
        return (inside * core + outside * (1.0 - core)) * alpha;
    }
    case kPulse: {
        float coreA = 1.0 - smoothstep(0.30, 0.30 + aa * 1.5, d);
        float halo = 0.16 * (1.0 - smoothstep(0.55, 1.0, d));
        return premul(rgb, max(coreA, halo) * alpha);
    }
    case kVignette:
    case kHalo: {
        float g = exp(-d * d * 3.0) * edgeFade;
        return premul(rgb, g * alpha);
    }
    case kLine: {
        // local.x along the segment (world units, centered), local.y across in half widths.
        float across = abs(in.local.y);
        float core = 1.0 - smoothstep(1.0, 1.0 + fwidth(across) * 1.5, across);
        float along = abs(in.local.x) / max(in.extent, 1e-3);
        float fade = 1.0 - smoothstep(0.9, 1.02, along);
        return premul(rgb, core * alpha * fade * in.params.z);
    }
    case kTrack: {
        float w = in.params.z;
        float ring = 1.0 - smoothstep(w, w + aa, abs(d - 1.0));
        return premul(rgb, ring * alpha);
    }
    case kTrackGlow: {
        float w = in.params.w;
        float ring = 1.0 - smoothstep(w, w + aa, abs(d - 1.0));
        float ang = atan2(in.local.y, in.local.x);
        float diff = abs(ang - in.params.z);
        diff = min(diff, 2.0 * M_PI_F - diff);
        float along = exp(-(diff * diff) / (0.15 * 0.15));
        return premul(rgb, ring * along * alpha);
    }
    case kDot: {
        float outer = 1.0 - smoothstep(1.0 - aa, 1.0, d);
        float beat = 0.5 + 0.5 * sin(u.time * 4.0);
        float inner = (1.0 - smoothstep(0.64 - aa, 0.64, d)) * (1.0 - in.params.w * 0.55 * beat * u.motion);
        float4 o = over(premul(rgb, inner), float4(0.059, 0.067, 0.090, 1.0) * outer);
        return o * alpha;
    }
    default:
        return float4(0);
    }
}
