Texture2D<float4> tex : register(t0);
SamplerState samp : register(s0);

struct VSInput {
    float2 pos : POSITION;
    float2 uv : TEXCOORD0;
    float alpha : TEXCOORD1;
};

struct PSInput {
    float4 pos : SV_POSITION;
    float2 uv : TEXCOORD0;
    float alpha : TEXCOORD1;
};

PSInput VSMain(VSInput input) {
    PSInput o;
    o.pos = float4(input.pos, 0.0, 1.0);
    o.uv = input.uv;
    o.alpha = input.alpha;
    return o;
}

float4 PSMain(PSInput input) : SV_TARGET {
    float4 c = tex.Sample(samp, input.uv);
    // Smooth sub-pixel anti-aliasing along the curved Genie funnel edges.
    float dx = max(fwidth(input.uv.x), 1e-5);
    float dy = max(fwidth(input.uv.y), 1e-5);
    float ex = saturate(min(input.uv.x, 1.0 - input.uv.x) / dx);
    float ey = saturate(min(input.uv.y, 1.0 - input.uv.y) / dy);
    float edge = ex * ey;
    float m = edge * input.alpha;
    return c * m;
}
