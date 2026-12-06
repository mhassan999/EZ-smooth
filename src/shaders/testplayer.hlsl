// The synthetic video of --test-player. Frame N is a pure function of N, so any frame can
// be reproduced exactly: a textured background scrolling 6 px per frame, five moving
// discs, a scene colour that changes at every shot change, and frame N's number as a
// 24-bit barcode (white = 1) in the top-left corner. In a recording, a clean barcode is a
// real frame; grey bars are a generated frame (the bits that differ between N and N+1).

cbuffer P : register(b0)
{
    uint W;
    uint H;
    uint N;
    uint SCENE;
};

float4 vs_full(uint id : SV_VertexID) : SV_Position
{
    const float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}

float3 hsv(float h, float s, float v)
{
    const float3 k = saturate(abs(frac(h + float3(0, 2.0 / 3, 1.0 / 3)) * 6 - 3) - 1);
    return v * lerp(1, k, s);
}

float4 ps_test(float4 pos : SV_Position) : SV_Target
{
    const float2 p = floor(pos.xy);
    const uint2 b = (uint2)max(p - 16, 0) / 24;
    if (p.x >= 16 && p.y >= 16 && b.x < 12 && b.y < 2)
        return ((N >> (b.y * 12 + b.x)) & 1) ? float4(1, 1, 1, 1) : float4(0, 0, 0, 1);
    if (p.x >= 8 && p.y >= 8 && p.x < 16 + 12 * 24 + 8 && p.y < 16 + 48 + 8)
        return float4(0.5, 0.5, 0.5, 1);

    const float n = (float)N;
    const float hue = frac(SCENE * 0.381966);
    float3 c = hsv(hue, 0.55, 0.2 + 0.55 * p.y / H);
    // scrolling texture: soft checker with a diagonal ripple
    const float2 q = p + float2(n * 6.0, 0);
    const float chk = (((int)floor(q.x / 48) + (int)floor(q.y / 48)) & 1) ? 1.0 : 0.0;
    c = lerp(c, c * 1.35 + 0.05, 0.35 * chk + 0.15 * sin((q.x + q.y) * 0.07));
    // moving discs
    [unroll] for (int k = 0; k < 5; k++)
    {
        const float speed = 3.0 + 2.5 * k;
        const float2 ctr = float2(fmod(150.0 + k * 260.0 + n * speed, (float)W + 240.0) - 120.0,
                                  H * (0.25 + 0.13 * k) + 60.0 * sin(n * 0.045 + k));
        const float d = length(p - ctr);
        if (d < 70.0)
            c = lerp(c, hsv(hue + 0.15 * (k + 1), 0.8, 0.95), saturate(70.0 - d));
    }
    return float4(saturate(c), 1);
}
