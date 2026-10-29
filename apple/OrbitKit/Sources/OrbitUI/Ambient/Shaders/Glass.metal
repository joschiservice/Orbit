// Glass glyphs for the ambient clock.
//
// Inputs (all the size of the output)
//   coverage  r8: crisp, anti-aliased glyph coverage (CoreText)
//   small     r16f: coverage blurred a little  -> bevel profile
//   large     r16f: coverage blurred a lot     -> lens body + contact shadow
//   backdrop  the photo (or the blurred colour field) exactly as it is drawn behind the clock
// The two blurs are separable Gaussians computed by `glass_blur` below (once per minute).
//
// The blurred mask is a height field. Its gradient gives a surface normal, which
//   * offsets the backdrop lookup (refraction, with a little chromatic dispersion),
//   * lights the bevel from a fixed top-left light (lighter top-left, darker bottom-right),
//   * adds a tight specular, a broad soft sheen, a Fresnel rim and a small caustic.
// Outside the glyphs the shifted large blur becomes a soft contact shadow tinted with the
// image's deep colour. Output is premultiplied RGBA.
//
// Compiled at runtime from source (like Topology.metal), so `swift build` needs no Metal toolchain.

#include <metal_stdlib>
using namespace metal;

struct GlassUniforms {
    float4 size;        // out w, h, 1/w, 1/h (pixels)
    float4 backdropMap; // backdrop uv = pixel * xy + zw
    float4 tint;        // palette tint rgb, amount (tiny)
    float4 deep;        // shadow/halo rgb, contact shadow opacity
    float4 rimColor;    // rim/caustic tint rgb, face brightness gain
    float4 params;      // refraction px, normal scale (px), specular, rim
    float4 params2;     // dispersion, shadow dx px, shadow dy px, magnify (0 = none)
    float4 center;      // glyph block centre in pixels (xy), halo opacity, caustic strength
    // The editorial scrim (two gradients of the deep colour) sits between photo and glass.
    float4 scrimMap;    // screen uv = pixel * xy + zw
    float4 scrimA;      // left gradient: alpha at x=0, alpha at mid stop, mid stop x, end x
    float4 scrimB;      // bottom gradient: alpha at bottom, end (fraction of height), enabled, unused
    float4 scrimColor;  // rgb
};

static inline float scrimAlpha(constant GlassUniforms &u, float2 px) {
    if (u.scrimB.z < 0.5) return 0.0;
    float2 suv = px * u.scrimMap.xy + u.scrimMap.zw;
    float x = suv.x;
    float aL = x < u.scrimA.z ? mix(u.scrimA.x, u.scrimA.y, saturate(x / u.scrimA.z))
                              : mix(u.scrimA.y, 0.0, saturate((x - u.scrimA.z) / max(1e-3, u.scrimA.w - u.scrimA.z)));
    float aB = u.scrimB.x * saturate(1.0 - (1.0 - suv.y) / max(1e-3, u.scrimB.y));
    return 1.0 - (1.0 - aL) * (1.0 - aB);
}

struct GlassVOut {
    float4 position [[position]];
    float2 uv;
};

vertex GlassVOut glass_vertex(uint vid [[vertex_id]]) {
    // Full-screen triangle; uv origin top-left.
    float2 p = float2((vid << 1) & 2, vid & 2);
    GlassVOut o;
    o.position = float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
    o.uv = p;
    return o;
}

struct BlurParams {
    float2 direction;   // (1,0) or (0,1)
    float sigma;        // pixels
    int radius;         // taps each side
};

kernel void glass_blur(texture2d<float, access::read> src [[texture(0)]],
                       texture2d<float, access::write> dst [[texture(1)]],
                       constant BlurParams &p [[buffer(0)]],
                       uint2 gid [[thread_position_in_grid]]) {
    uint w = dst.get_width(), h = dst.get_height();
    if (gid.x >= w || gid.y >= h) return;
    float acc = 0, wsum = 0;
    float inv = 1.0 / (2.0 * p.sigma * p.sigma);
    int2 dir = int2(p.direction);
    for (int i = -p.radius; i <= p.radius; i++) {
        int2 q = int2(gid) + dir * i;
        float wt = exp(-float(i * i) * inv);
        wsum += wt;
        if (q.x < 0 || q.y < 0 || q.x >= int(w) || q.y >= int(h)) continue;   // zero outside
        acc += src.read(uint2(q)).r * wt;
    }
    dst.write(float4(acc / wsum, 0, 0, 1), gid);
}

// Bevel profile: a quarter circle from the glyph edge (small blur = 0.5) to the flat face
// (small blur ≈ 1). Narrow and round, so the flat face dominates.
static inline float bevelT(float g) { return saturate((g - 0.5) / 0.46); }
static inline float heightAt(texture2d<float> small, sampler s, float2 uv) {
    float t = bevelT(small.sample(s, uv).r);
    float k = 1.0 - t;
    return sqrt(max(0.0, 1.0 - k * k));
}

fragment float4 glass_fragment(GlassVOut in [[stage_in]],
                               texture2d<float> coverage [[texture(0)]],
                               texture2d<float> small [[texture(1)]],
                               texture2d<float> large [[texture(2)]],
                               texture2d<float> backdrop [[texture(3)]],
                               constant GlassUniforms &u [[buffer(0)]]) {
    constexpr sampler ms(address::clamp_to_zero, filter::linear);
    constexpr sampler bs(address::clamp_to_edge, filter::linear);

    float2 px = in.uv * u.size.xy;
    float2 texel = u.size.zw;
    float a = coverage.sample(ms, in.uv).r;
    float g = small.sample(ms, in.uv).r;

    // ---- outside: a soft, low-opacity contact shadow offset down, plus a faint halo that
    // darkens the photo right around the glyphs (legibility comes from here, not from filling them)
    float2 sOff = float2(u.params2.y, u.params2.z) * texel;
    float shadow = large.sample(ms, in.uv - sOff).r * u.deep.a;
    float halo = large.sample(ms, in.uv).r * u.center.z;
    float outA = (1.0 - (1.0 - shadow) * (1.0 - halo)) * (1.0 - a);
    if (a < 0.002) {
        return float4(u.deep.rgb * outA, outA);
    }

    // ---- surface normal (y down, z towards the viewer)
    float2 d = texel * 1.0;
    float hx = heightAt(small, ms, in.uv + float2(d.x, 0)) - heightAt(small, ms, in.uv - float2(d.x, 0));
    float hy = heightAt(small, ms, in.uv + float2(0, d.y)) - heightAt(small, ms, in.uv - float2(0, d.y));
    float3 n = normalize(float3(-float2(hx, hy) * 0.5 * u.params.y, 1.0));
    float slope = length(n.xy);
    float t = bevelT(g);                                  // 0 at the edge, 1 on the face
    float bevel = 1.0 - smoothstep(0.55, 1.0, t);         // where the bevel is

    float3 L = normalize(float3(-0.52, -0.68, 0.92));     // light from the upper left
    float3 H = normalize(L + float3(0, 0, 1));
    float2 toLight = normalize(L.xy);
    float2 dir = n.xy / max(slope, 1e-4);                 // outward direction of the bevel
    float facingLight = saturate(dot(dir, toLight));
    float facingAway = saturate(-dot(dir, toLight));
    float facingDown = saturate(dir.y);

    // ---- refraction: the face magnifies a little, the bevel bends the scene strongly
    float2 c = u.center.xy;
    float2 base = c + (px - c) * (1.0 - u.params2.w);
    float2 off = -n.xy * u.params.x;
    float disp = u.params2.x;
    float2 uvR = (base + off * (1.0 + disp)) * u.backdropMap.xy + u.backdropMap.zw;
    float2 uvG = (base + off) * u.backdropMap.xy + u.backdropMap.zw;
    float2 uvB = (base + off * (1.0 - disp)) * u.backdropMap.xy + u.backdropMap.zw;
    float3 refr = float3(backdrop.sample(bs, uvR).r, backdrop.sample(bs, uvG).g, backdrop.sample(bs, uvB).b);
    refr = mix(refr, u.scrimColor.rgb, scrimAlpha(u, base + off));

    // Clear glass: the photo, slightly brighter (no grey fill); at most a whisper of the palette.
    float3 col = refr * u.rimColor.a;
    col = mix(col, u.tint.rgb, u.tint.a);
    // The bevel catches a little light on the lit side and loses a little on the far side.
    col += bevel * facingLight * slope * 0.10;
    col *= 1.0 - bevel * facingAway * slope * 0.12;

    // ---- light does the drawing
    float edgeBand = smoothstep(0.02, 0.09, t) * (1.0 - smoothstep(0.16, 0.34, t));   // thin, at the edge
    float rimLit = edgeBand * pow(facingLight, 1.3) * 1.9;                                  // crisp upper-left rim
    float rimFar = edgeBand * pow(facingAway, 1.6) * 0.45;                            // internal reflection
    float spec = pow(saturate(dot(n, H)), 140.0) * bevel
               + pow(saturate(dot(n, H)), 22.0) * bevel * facingLight * 0.16;   // soft shoulder glow                             // highlight on the shoulder
    float causticBand = smoothstep(0.2, 0.45, t) * (1.0 - smoothstep(0.6, 0.95, t));
    float caustic = causticBand * pow(facingDown, 1.5) * u.center.w;                  // light focused near the bottom
    float sheen = (1.0 - bevel) * 0.008 * saturate(1.0 - (in.uv.x * 0.5 + in.uv.y * 0.9));

    float3 rim = u.rimColor.rgb;
    col += rim * (rimLit + rimFar) * u.params.w;
    col += float3(spec * u.params.z);
    col += (refr * 1.6 + rim * 0.3) * caustic;
    col += sheen;
    col = saturate(col);

    // Premultiplied: glass where covered, shadow/halo elsewhere.
    float3 rgb = col * a + u.deep.rgb * outA;
    return float4(rgb, a + outA);
}
