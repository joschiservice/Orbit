// Orbit topology renderer.
//
// One pipeline, one draw call: every visual (stars, edges, particles, orbs, rings,
// satellites) is an instanced quad whose fragment is an analytic SDF. Blending is
// additive (premultiplied, ONE/ONE) over a dark background, so glows accumulate.
//
// Loaded at runtime (MTLDevice.makeLibrary(source:)) from the package bundle so the
// same file works in `swift build`, Xcode apps and extensions.

#include <metal_stdlib>
using namespace metal;

// Must match `TopologyInstance` in TopologyRenderer.swift (48 bytes).
struct Instance {
    float2 a;        // center (circles) or segment start (lines), world units
    float2 b;        // segment end (lines) / unused
    float4 color;    // linear RGB + alpha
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
    float2 parallax;     // star parallax offset (points)
    float2 pad1;
};

enum Kind : int {
    kOrb = 0,         // node core + halo; z = selected, w = online
    kArc = 1,         // load ring; z = fraction 0…1, w = ring thickness (fraction of r)
    kSatellite = 2,   // service; z = pulse amount (starting), w = selected
    kParticle = 3,    // traffic particle
    kStar = 4,        // background star; z = twinkle phase; positions are in points (screen space)
    kLine = 5,        // edge; z = intensity
    kOrbit = 6,       // faint orbit path ring
    kSelect = 7,      // pulsing selection ring
    kNebula = 8,      // large soft background glow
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
        case kOrb: return 3.2;        // room for the halo
        case kArc: return 1.25;
        case kSatellite: return 3.0;
        case kParticle: return 2.5;
        case kStar: return 2.0;
        case kOrbit: return 1.08;
        case kSelect: return 1.45;
        case kNebula: return 1.0;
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
        // Oriented quad around segment a→b, widened for a soft glow.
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
    if (kind == kStar) {
        // Screen-space stars with a gentle parallax; they wrap around the view.
        float2 view = u.viewSize;
        float2 p = inst.a + u.parallax * inst.params.w;
        p = fmod(fmod(p, view) + view, view) - view * 0.5;
        float r = inst.params.x * s;
        float2 pts = p + c * r;
        o.position = float4(pts.x / (view.x * 0.5), -pts.y / (view.y * 0.5), 0, 1);
        o.local = c * s;
        o.extent = s;
        return o;
    }

    float r = inst.params.x * s;
    float2 world = inst.a + c * r;
    o.position = float4(toClip(world, u), 0, 1);
    o.local = c * s;           // in units of the instance radius
    o.extent = s;
    return o;
}

static inline float4 premul(float3 rgb, float a) { return float4(rgb * a, a); }

fragment float4 topology_fragment(VOut in [[stage_in]], constant Uniforms& u [[buffer(1)]]) {
    int kind = int(in.params.y);
    float3 rgb = in.color.rgb;
    float alpha = in.color.a;
    float d = length(in.local);          // distance in radius units (circle kinds)
    float aa = fwidth(d) * 1.2 + 1e-4;   // screen-space antialiasing width
    // Fade every glow to exactly zero before the quad edge (no visible square bounds).
    float edgeFade = 1.0 - smoothstep(in.extent * 0.7, in.extent * 0.98, d);

    switch (kind) {
    case kOrb: {
        float online = in.params.w;
        float selected = in.params.z;
        float core = 1.0 - smoothstep(1.0 - aa, 1.0 + aa, d);
        // Inner shading: brighter rim, slightly lit from the top-left.
        float2 lp = in.local - float2(-0.35, -0.35);
        float shade = 0.55 + 0.45 * (1.0 - smoothstep(0.0, 1.4, length(lp)));
        float rim = smoothstep(0.65, 1.0, d) * core;
        float halo = exp(-max(d - 1.0, 0.0) * (2.6 - selected * 0.8)) * (1.0 - core) * edgeFade;
        float breathe = 1.0 + 0.06 * sin(u.time * 1.3 + in.color.r * 7.0) * u.motion * online;
        float3 col = rgb * (core * shade * 0.85 + rim * 0.6) + rgb * halo * (0.55 + 0.45 * online) * breathe;
        float a = max(core, halo * 0.9) * alpha;
        return float4(col * alpha, a);
    }
    case kArc: {
        float frac = clamp(in.params.z, 0.0, 1.0);
        float thick = in.params.w;          // ring thickness as fraction of radius
        float ring = 1.0 - smoothstep(thick * 0.5 - aa, thick * 0.5 + aa, abs(d - 1.0));
        // Angle clockwise from 12 o'clock, 0…1.
        float ang = atan2(in.local.x, -in.local.y);
        float t = (ang < 0.0 ? ang + 2.0 * M_PI_F : ang) / (2.0 * M_PI_F);
        float edge = fwidth(t) * 1.5 + 1e-4;
        float on = 1.0 - smoothstep(frac - edge, frac + edge, t);
        float track = ring * 0.12;
        float lit = ring * on;
        // Leading-edge glow.
        float glow = exp(-abs(d - 1.0) / max(thick, 1e-3) * 1.6) * on * 0.35;
        float a = (track + lit + glow) * alpha;
        return float4(rgb * a, a);
    }
    case kSatellite: {
        float pulse = in.params.z;
        float selected = in.params.w;
        float beat = 0.5 + 0.5 * sin(u.time * 5.0);
        float scale = 1.0 + pulse * 0.25 * beat * u.motion;
        float dd = d / scale;
        float core = 1.0 - smoothstep(1.0 - aa, 1.0 + aa, dd);
        float halo = exp(-max(dd - 1.0, 0.0) * 2.2) * (1.0 - core) * (0.45 + 0.35 * pulse * beat + 0.4 * selected) * edgeFade;
        float ringSel = selected * (1.0 - smoothstep(0.08, 0.12, abs(dd - 1.9)));
        float3 col = rgb * (core * 1.05 + halo) + float3(1.0) * ringSel * 0.6;
        float a = clamp(core + halo + ringSel * 0.6, 0.0, 1.0) * alpha;
        return float4(col * alpha, a);
    }
    case kParticle: {
        float g = exp(-d * d * 2.2) * edgeFade;
        float a = g * alpha;
        return premul(rgb, a);
    }
    case kStar: {
        float tw = 0.65 + 0.35 * sin(u.time * (0.6 + fract(in.params.z * 13.1) * 1.7) + in.params.z * 6.28) * u.motion
                   + 0.35 * (1.0 - u.motion);
        float g = exp(-d * d * 3.0);
        float a = g * alpha * tw;
        return premul(rgb, a);
    }
    case kLine: {
        // local.x along the segment (world units, centered), local.y across in half widths.
        float across = abs(in.local.y);
        float core = 1.0 - smoothstep(0.6, 1.0 + fwidth(across), across);
        float glow = exp(-across * 1.3) * 0.35;
        float along = abs(in.local.x) / max(in.extent, 1e-3);
        float fade = 1.0 - smoothstep(0.85, 1.05, along);     // soften ends under the orbs
        float a = (core * 0.55 + glow) * alpha * fade * in.params.z;
        return premul(rgb, a);
    }
    case kOrbit: {
        float w = 0.012;
        float ring = 1.0 - smoothstep(w - aa, w + aa, abs(d - 1.0));
        float a = ring * alpha;
        return premul(rgb, a);
    }
    case kSelect: {
        float t = fract(u.time * 0.6) * u.motion;
        float r1 = 1.12 + t * 0.25;
        float w = 0.018;
        float ring = 1.0 - smoothstep(w - aa, w + aa, abs(d - 1.12));
        float wave = (1.0 - smoothstep(w - aa, w * 2.0 + aa, abs(d - r1))) * (1.0 - t) * u.motion;
        float a = (ring * 0.9 + wave * 0.6) * alpha;
        return premul(rgb, a);
    }
    case kNebula: {
        float g = exp(-d * d * 2.5) * edgeFade;
        float a = g * alpha;
        return premul(rgb, a);
    }
    default:
        return float4(0);
    }
}
