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
    float4 tint;        // inner tint rgb, amount
    float4 deep;        // shadow rgb, shadow opacity
    float4 rimColor;    // rim/caustic tint rgb, exposure
    float4 params;      // refraction px, normal scale (px), specular, rim
    float4 params2;     // dispersion, shadow dx px, shadow dy px, magnify (0 = none)
    float4 center;      // glyph block centre in pixels (xy), sheen strength, unused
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

static inline float heightAt(texture2d<float> small, texture2d<float> large, sampler s, float2 uv) {
    // A flat top face with a narrow rounded bevel (small blur), plus a hint of lens curvature.
    float g = small.sample(s, uv).r;
    return 0.86 * smoothstep(0.42, 0.97, g) + 0.14 * large.sample(s, uv).r;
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

    // ---- contact shadow (outside the glyphs), tinted with the photo's deep colour
    float2 sOff = float2(u.params2.y, u.params2.z) * texel;
    float soft = large.sample(ms, in.uv - sOff).r;
    float contact = small.sample(ms, in.uv - sOff * 0.4).r;
    float shadowA = saturate(soft * 0.7 + contact * 0.5) * u.deep.a * (1.0 - a);
    if (a < 0.002) {
        return float4(u.deep.rgb * shadowA, shadowA);
    }

    // ---- surface normal from the height field (y down, z towards the viewer)
    float2 d = texel * 1.25;
    float hx = heightAt(small, large, ms, in.uv + float2(d.x, 0)) - heightAt(small, large, ms, in.uv - float2(d.x, 0));
    float hy = heightAt(small, large, ms, in.uv + float2(0, d.y)) - heightAt(small, large, ms, in.uv - float2(0, d.y));
    float2 grad = float2(hx, hy) / 2.5;
    float3 n = normalize(float3(-grad * u.params.y, 1.0));
    float slope = length(n.xy);

    float3 L = normalize(float3(-0.52, -0.68, 0.92));     // light from the top-left, in front
    float3 V = float3(0, 0, 1);
    float3 H = normalize(L + V);
    float2 toLight = normalize(L.xy);
    float2 dir = n.xy / max(slope, 1e-4);
    float facingLight = saturate(dot(dir, toLight));
    float facingAway = saturate(-dot(dir, toLight));

    // ---- refraction: the thick body magnifies, the bevel pulls the scene in from further away
    float2 c = u.center.xy;
    float2 base = c + (px - c) * (1.0 - u.params2.w);
    float2 off = -n.xy * u.params.x;
    float disp = u.params2.x;
    float2 uvR = (base + off * (1.0 + disp)) * u.backdropMap.xy + u.backdropMap.zw;
    float2 uvG = (base + off) * u.backdropMap.xy + u.backdropMap.zw;
    float2 uvB = (base + off * (1.0 - disp)) * u.backdropMap.xy + u.backdropMap.zw;
    float3 refr = float3(backdrop.sample(bs, uvR).r, backdrop.sample(bs, uvG).g, backdrop.sample(bs, uvB).b);
    refr = mix(refr, u.scrimColor.rgb, scrimAlpha(u, base + off));
    float lum = dot(refr, float3(0.2126, 0.7152, 0.0722));
    refr = mix(float3(lum), refr, 1.0) * u.rimColor.a;           // clear glass: a touch of extra colour
    float3 col = mix(refr, u.tint.rgb, u.tint.a);                  // adaptive tint for legibility

    // ---- bevel shading: lighter top-left, darker bottom-right
    float rel = dot(n, L) - L.z;
    col *= 1.0 + 0.6 * rel;
    col += 0.22 * max(rel, 0.0);
    // Total internal reflection darkens the steepest part of the bevel, mostly away from the light.
    float tir = smoothstep(0.55, 0.92, slope);
    col *= 1.0 - tir * (0.08 + 0.24 * facingAway);

    // ---- reflection of a soft studio light (Schlick Fresnel)
    float3 r = reflect(-V, n);
    float env = 0.06 + 0.9 * pow(saturate(dot(r, L)), 3.0);
    float F = 0.04 + 0.96 * pow(1.0 - saturate(n.z), 3.0);
    col = mix(col, float3(env), saturate(F * 1.3));

    // ---- highlights
    float spec = pow(saturate(dot(n, H)), 260.0) * 1.2
               + pow(saturate(dot(n, H)), 14.0) * 0.32 * smoothstep(0.08, 0.5, slope) * (0.3 + 0.7 * facingLight);
    // Thin bright line along the outer edge facing the light.
    float rimLine = smoothstep(0.47, 0.55, g) * (1.0 - smoothstep(0.55, 0.7, g));
    // Caustic: light focused through the body brightens the inner edge away from the light.
    float caustic = facingAway * smoothstep(0.15, 0.45, slope) * (1.0 - smoothstep(0.6, 0.9, slope));
    // A faint sky reflection across the flat face, brighter towards the top-left.
    float sheen = (1.0 - slope) * u.center.z * saturate(1.15 - (in.uv.x * 0.45 + in.uv.y * 0.9));

    col += float3(spec * u.params.z + sheen);
    col += u.rimColor.rgb * (rimLine * (0.15 + 0.85 * facingLight) * u.params.w + caustic * 0.16);
    col = saturate(col);

    // Premultiplied: glass where covered, shadow elsewhere.
    float3 rgb = col * a + u.deep.rgb * shadowA;
    return float4(rgb, a + shadowA);
}
