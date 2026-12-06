// RIFE v4.6 (IFNet) on Direct3D 11 compute, reproducing rife-ncnn-vulkan's flownet graph.
//
// Feature maps are channel-packed: element (g, y, x) holds channels 4g..4g+3 at pixel
// (x, y), index (g * H + y) * W + x, stored as 4 halves (uint2) like ncnn's fp16 storage;
// all arithmetic is fp32. Flow and mask stay fp32.
//
// Per block (scale s = 8, 4, 2, 1; or 16, 8, 4, 2 when running at half scale):
//   prep    -> block input at the block's resolution R (frame / s)
//   conv    -> 3x3 stride 2 (to R/2), 3x3 stride 2 (to R/4), 8 residual 3x3 convs
//              (leaky(conv(x) + x)), every conv followed by LeakyReLU(0.2)
//   deconv  -> 4x4 stride 2 transposed conv to R/2, written pixel-shuffled at R:
//              ShufA = flow delta (4 ch), ShufB = mask delta
//   head    -> Flow += s * bilinear_up(ShufA), Mask += bilinear_up(ShufB) at full res
// final     -> sigmoid(Mask) blend of the two warped frames (pixel shader).
//
// Bilinear resampling follows ncnn's Interp (align_corner = 0), which is PyTorch's
// align_corners=False: sample at (x + 0.5) / scale - 0.5, clamped to the edge.
// Warping follows RIFE's grid_sample(border, align_corners=True): sample the image at
// p + flow, clamped to the padded frame.

cbuffer Params : register(b0)
{
    uint OW;     // output width / height of this pass
    uint OH;
    uint IW;     // input width / height
    uint IH;
    uint ICG;    // input channel groups (float4)
    uint OCG;    // output channel groups
    uint SCALE;  // block scale s
    uint FIRST;  // head: first block assigns instead of adding
    uint FW;     // padded frame size (Flow / Mask buffers)
    uint FH;
    uint RW;     // real frame size (image reads)
    uint RH;
};

// ------------------------------------------------------------------ helpers

uint2 pack4(float4 v)
{
    return uint2(f32tof16(v.x) | (f32tof16(v.y) << 16), f32tof16(v.z) | (f32tof16(v.w) << 16));
}

float4 unpack4(uint2 u)
{
    return float4(f16tof32(u.x), f16tof32(u.x >> 16), f16tof32(u.y), f16tof32(u.y >> 16));
}

// The padded frame is zero beyond the real image, as in RIFE (F.pad) and rife-ncnn-vulkan.
float3 texel(Texture2D<float4> t, int x, int y)
{
    if (x >= (int)RW || y >= (int)RH) return 0;
    return t.Load(int3(max(x, 0), max(y, 0), 0)).rgb;
}

float3 warp(Texture2D<float4> t, float sx, float sy)
{
    sx = clamp(sx, 0.0, (float)FW - 1.0);
    sy = clamp(sy, 0.0, (float)FH - 1.0);
    int x0 = (int)floor(sx), y0 = (int)floor(sy);
    float ax = sx - x0, ay = sy - y0;
    int x1 = min(x0 + 1, (int)FW - 1), y1 = min(y0 + 1, (int)FH - 1);
    float3 a = texel(t, x0, y0), b = texel(t, x1, y0);
    float3 c = texel(t, x0, y1), d = texel(t, x1, y1);
    return lerp(lerp(a, b, ax), lerp(c, d, ax), ay);
}

// ------------------------------------------------------------------ prep

#ifdef PREP
Texture2D<float4> Img0 : register(t0);
Texture2D<float4> Img1 : register(t1);
StructuredBuffer<float4> Flow : register(t2);
StructuredBuffer<float> Mask : register(t3);
RWStructuredBuffer<uint2> Out : register(u0);

// Block 0: (img0, img1, timestep) downscaled -> 2 planes (8 ch, the last one zero).
// Blocks 1-3: (warp(img0), warp(img1), timestep, mask) downscaled, then flow / s
//             -> 3 planes (12 ch).
// With s even the downscale samples (s*x + s/2 - 1, +1) at weight 1/2 each, per axis.
[numthreads(16, 16, 1)]
void prep(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= OW || id.y >= OH) return;
    const uint plane = OW * OH, i = id.y * OW + id.x;
    int bx = (int)id.x, by = (int)id.y, n = 1;
    if (SCALE > 1)
    {
        bx = (int)(id.x * SCALE + SCALE / 2) - 1;
        by = (int)(id.y * SCALE + SCALE / 2) - 1;
        n = 2;
    }
    float3 w0 = 0, w1 = 0;
    float m = 0;
    float4 f = 0;
    for (int dy = 0; dy < n; dy++)
    {
        for (int dx = 0; dx < n; dx++)
        {
            const int x = bx + dx, y = by + dy;
#if FIRST_BLOCK
            w0 += texel(Img0, x, y);
            w1 += texel(Img1, x, y);
#else
            const uint p = (uint)y * FW + (uint)x;
            const float4 fl = Flow[p];
            w0 += warp(Img0, x + fl.x, y + fl.y);
            w1 += warp(Img1, x + fl.z, y + fl.w);
            m += Mask[p];
            f += fl;
#endif
        }
    }
    const float k = 1.0 / (n * n);
    w0 *= k; w1 *= k; m *= k; f *= k;
    Out[i] = pack4(float4(w0, w1.r));
#if FIRST_BLOCK
    Out[plane + i] = pack4(float4(w1.g, w1.b, 0.5, 0.0));
#else
    Out[plane + i] = pack4(float4(w1.g, w1.b, 0.5, m));
    Out[2 * plane + i] = pack4(f / (float)SCALE);
#endif
}
#endif

// ------------------------------------------------------------------ 3x3 conv

#ifdef CONV
// Each group: a 16x16 output tile, OCT float4 groups (4*OCT output channels); the host
// picks OCT per layer so small layers still launch enough groups to fill the GPU.
// Each thread: 2x2 output pixels x 4*OCT channels. Inputs go through groupshared memory
// one channel group (4 ch) at a time. Stride 1 keeps the thread's 4x4 input window in
// registers; stride 2 reads its 4 inputs per tap from groupshared memory.
// Weights are read with group-uniform addresses (the compiler keeps them scalar).
#define TS 16
#define IT ((TS - 1) * STRIDE + 3)
#define NB (STRIDE + 3)

StructuredBuffer<uint2> In : register(t0);
StructuredBuffer<float4> Wt : register(t1);    // [icg][tap 9][ic 4][og OCG] float4 over 4 oc
StructuredBuffer<float4> Bias : register(t2);  // [OCG]
StructuredBuffer<uint2> Res : register(t3);    // residual input (RES only)
RWStructuredBuffer<uint2> Out : register(u0);

groupshared float4 tile[IT * IT];

[numthreads(8, 8, 1)]
void conv(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID, uint li : SV_GroupIndex)
{
    const int ox0 = (int)gid.x * TS, oy0 = (int)gid.y * TS;
    const int ix0 = ox0 * STRIDE - 1, iy0 = oy0 * STRIDE - 1;
    const uint ob = gid.z;
    const int lx = (int)tid.x * 2 * STRIDE, ly = (int)tid.y * 2 * STRIDE;

    float4 acc[2][2][OCT];
    [unroll] for (int a = 0; a < 2; a++)
        [unroll] for (int b = 0; b < 2; b++)
            [unroll] for (int o = 0; o < OCT; o++)
                acc[a][b][o] = 0;

    for (uint icg = 0; icg < ICG; icg++)
    {
        const uint ibase = icg * IH * IW;
        for (uint e = li; e < IT * IT; e += 64)
        {
            const int ty = (int)(e / IT), tx = (int)(e - (uint)ty * IT);
            const int x = ix0 + tx, y = iy0 + ty;
            float4 v = 0;
            if (x >= 0 && y >= 0 && x < (int)IW && y < (int)IH)
                v = unpack4(In[ibase + (uint)y * IW + (uint)x]);
            tile[e] = v;
        }
        const uint wb = icg * 36 * OCG + ob * OCT;
        GroupMemoryBarrierWithGroupSync();

#if STRIDE == 1
        float4 nb[NB][NB];
        [unroll] for (int r = 0; r < NB; r++)
            [unroll] for (int c = 0; c < NB; c++)
                nb[r][c] = tile[(ly + r) * IT + lx + c];
#endif
        [unroll] for (int t = 0; t < 9; t++)
        {
            const int ky = t / 3, kx = t % 3;
            float4 xs[2][2];
            [unroll] for (int py = 0; py < 2; py++)
                [unroll] for (int px = 0; px < 2; px++)
#if STRIDE == 1
                    xs[py][px] = nb[py + ky][px + kx];
#else
                    xs[py][px] = tile[(ly + py * STRIDE + ky) * IT + lx + px * STRIDE + kx];
#endif
            [unroll] for (int o = 0; o < OCT; o++)
            {
                const float4 w0 = Wt[wb + (t * 4 + 0) * OCG + o];
                const float4 w1 = Wt[wb + (t * 4 + 1) * OCG + o];
                const float4 w2 = Wt[wb + (t * 4 + 2) * OCG + o];
                const float4 w3 = Wt[wb + (t * 4 + 3) * OCG + o];
                [unroll] for (int py = 0; py < 2; py++)
                    [unroll] for (int px = 0; px < 2; px++)
                    {
                        const float4 x = xs[py][px];
                        acc[py][px][o] += x.x * w0 + x.y * w1 + x.z * w2 + x.w * w3;
                    }
            }
        }
        GroupMemoryBarrierWithGroupSync();
    }

    [unroll] for (int py = 0; py < 2; py++)
        [unroll] for (int px = 0; px < 2; px++)
        {
            const int x = ox0 + (int)tid.x * 2 + px, y = oy0 + (int)tid.y * 2 + py;
            if (x < (int)OW && y < (int)OH)
            {
                [unroll] for (int o = 0; o < OCT; o++)
                {
                    const uint og = ob * OCT + o;
                    const uint idx = (og * OH + (uint)y) * OW + (uint)x;
                    float4 r = acc[py][px][o] + Bias[og];
#if RES
                    r += unpack4(Res[idx]);
#endif
                    Out[idx] = pack4(r >= 0 ? r : 0.2 * r);
                }
            }
        }
}
#endif

// ------------------------------------------------------------------ deconv

#ifdef DECONV
// ConvTranspose2d(c, 24, k4, s2, p1) + PixelShuffle(2), keeping the 5 used channels.
// ncnn semantics: out[2i + ky - 1][2j + kx - 1] += in[i][j] * W[oc][ic][ky][kx], so a
// deconv pixel at even row 2a takes rows a (ky 1) and a-1 (ky 3); at odd row 2a+1, rows
// a+1 (ky 0) and a (ky 2). Same for columns. Deconv channel 4c+ph lands in shuffled
// channel c at sub-pixel ph = dy*2+dx, so plane c's 4 components are its 4 sub-pixels.
// Each thread: one input-aligned position (2x2 deconv px -> 4x4 shuffled px), PL of the
// 5 planes (PL = 1 spreads the planes over 5x more groups, for small layers).
#ifndef PL
#define PL 5
#endif
StructuredBuffer<uint2> In : register(t0);     // [ICG][IH][IW]
StructuredBuffer<float4> Wt : register(t1);    // [icg][tap 16][ic 4][plane 5]
StructuredBuffer<float4> Bias : register(t2);  // [5]
RWByteAddressBuffer ShufA : register(u0);      // float4 per pixel
RWStructuredBuffer<float> ShufB : register(u1);

#define DT 8
groupshared float4 dtile[(DT + 2) * (DT + 2)];
// (row offset in the 3x3 neighbourhood, kernel index) for even / odd output rows
static const int RO[2][2] = { { 1, 0 }, { 2, 1 } };
static const int KO[2][2] = { { 1, 3 }, { 0, 2 } };

[numthreads(DT, DT, 1)]
void deconv(uint3 gid : SV_GroupID, uint3 tid : SV_GroupThreadID, uint li : SV_GroupIndex)
{
    const int ax = (int)(gid.x * DT + tid.x), ay = (int)(gid.y * DT + tid.y);
    const int tx0 = (int)gid.x * DT - 1, ty0 = (int)gid.y * DT - 1;
    const uint p0 = gid.z * PL;
    float4 acc[2][2][PL];
    [unroll] for (int i = 0; i < 2; i++)
        [unroll] for (int j = 0; j < 2; j++)
            [unroll] for (int p = 0; p < PL; p++)
                acc[i][j][p] = 0;

    for (uint icg = 0; icg < ICG; icg++)
    {
        const uint ibase = icg * IH * IW;
        for (uint e = li; e < (DT + 2) * (DT + 2); e += DT * DT)
        {
            const int ty = (int)(e / (DT + 2)), tx = (int)(e - (uint)ty * (DT + 2));
            const int x = tx0 + tx, y = ty0 + ty;
            float4 v = 0;
            if (x >= 0 && y >= 0 && x < (int)IW && y < (int)IH)
                v = unpack4(In[ibase + (uint)y * IW + (uint)x]);
            dtile[e] = v;
        }
        GroupMemoryBarrierWithGroupSync();

        float4 nb[3][3];
        [unroll] for (int r = 0; r < 3; r++)
            [unroll] for (int c = 0; c < 3; c++)
                nb[r][c] = dtile[(tid.y + r) * (DT + 2) + tid.x + c];

        const uint wb = icg * 16 * 4 * 5;
        [unroll] for (int i = 0; i < 2; i++)
            [unroll] for (int ti = 0; ti < 2; ti++)
                [unroll] for (int j = 0; j < 2; j++)
                    [unroll] for (int tj = 0; tj < 2; tj++)
                    {
                        const float4 x = nb[RO[i][ti]][RO[j][tj]];
                        const uint tap = KO[i][ti] * 4 + KO[j][tj];
                        [unroll] for (int p = 0; p < PL; p++)
                        {
                            const uint w = wb + tap * 20 + p0 + p;
                            acc[i][j][p] += x.x * Wt[w] + x.y * Wt[w + 5] + x.z * Wt[w + 10] + x.w * Wt[w + 15];
                        }
                    }
        GroupMemoryBarrierWithGroupSync();
    }

    // deconv output is (2 IW, 2 IH); shuffled output is (4 IW, 4 IH) = (OW, OH)
    [unroll] for (int ei = 0; ei < 2; ei++)
        [unroll] for (int ej = 0; ej < 2; ej++)
        {
            const int oy = ay * 2 + ei, ox = ax * 2 + ej;
            if (ox < (int)IW * 2 && oy < (int)IH * 2)
            {
                float4 v[PL];
                [unroll] for (int p = 0; p < PL; p++) v[p] = acc[ei][ej][p] + Bias[p0 + p];
                [unroll] for (int dy = 0; dy < 2; dy++)
                    [unroll] for (int dx = 0; dx < 2; dx++)
                    {
                        const int ph = dy * 2 + dx;
                        const uint s = (uint)(oy * 2 + dy) * OW + (uint)(ox * 2 + dx);
#if PL == 5
                        ShufA.Store4(s * 16, asuint(float4(v[0][ph], v[1][ph], v[2][ph], v[3][ph])));
                        ShufB[s] = v[4][ph];
#else
                        if (p0 < 4)
                            ShufA.Store(s * 16 + p0 * 4, asuint(v[0][ph]));
                        else
                            ShufB[s] = v[0][ph];
#endif
                    }
            }
        }
}
#endif

// ------------------------------------------------------------------ head

#ifdef HEAD
ByteAddressBuffer ShufA : register(t0);          // (IW, IH) float4 per pixel
StructuredBuffer<float> ShufB : register(t1);
RWStructuredBuffer<float4> Flow : register(u0);  // (OW, OH) = (FW, FH)
RWStructuredBuffer<float> Mask : register(u1);

[numthreads(16, 16, 1)]
void head(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= OW || id.y >= OH) return;
    float4 f;
    float m;
    if (SCALE == 1)
    {
        const uint s = id.y * IW + id.x;
        f = asfloat(ShufA.Load4(s * 16));
        m = ShufB[s];
    }
    else
    {
        const float fx = clamp(((float)id.x + 0.5) / SCALE - 0.5, 0.0, (float)IW - 1.0);
        const float fy = clamp(((float)id.y + 0.5) / SCALE - 0.5, 0.0, (float)IH - 1.0);
        const uint x0 = (uint)fx, y0 = (uint)fy;
        const uint x1 = min(x0 + 1, IW - 1), y1 = min(y0 + 1, IH - 1);
        const float ax = fx - x0, ay = fy - y0;
        const float4 f00 = asfloat(ShufA.Load4((y0 * IW + x0) * 16)), f01 = asfloat(ShufA.Load4((y0 * IW + x1) * 16));
        const float4 f10 = asfloat(ShufA.Load4((y1 * IW + x0) * 16)), f11 = asfloat(ShufA.Load4((y1 * IW + x1) * 16));
        f = lerp(lerp(f00, f01, ax), lerp(f10, f11, ax), ay);
        m = lerp(lerp(ShufB[y0 * IW + x0], ShufB[y0 * IW + x1], ax), lerp(ShufB[y1 * IW + x0], ShufB[y1 * IW + x1], ax), ay);
    }
    const uint i = id.y * OW + id.x;
    f *= (float)SCALE;
    if (FIRST)
    {
        Flow[i] = f;
        Mask[i] = m;
    }
    else
    {
        Flow[i] += f;
        Mask[i] += m;
    }
}
#endif

// ------------------------------------------------------------------ final

#ifdef FINAL
Texture2D<float4> Img0 : register(t0);
Texture2D<float4> Img1 : register(t1);
StructuredBuffer<float4> Flow : register(t2);
StructuredBuffer<float> Mask : register(t3);

float4 vs_full(uint id : SV_VertexID) : SV_Position
{
    const float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps_final(float4 pos : SV_Position) : SV_Target
{
    const int x = (int)pos.x, y = (int)pos.y;
    const uint i = (uint)y * FW + (uint)x;
    const float4 f = Flow[i];
    const float m = 1.0 / (1.0 + exp(-Mask[i]));
    const float3 a = warp(Img0, x + f.x, y + f.y);
    const float3 b = warp(Img1, x + f.z, y + f.w);
    return float4(saturate(a * m + b * (1.0 - m)), 1.0);
}
#endif

// ------------------------------------------------------------------ stats

#ifdef STATS
// How much the two warped frames disagree, sampled on a 4x4 grid: mean |w0 - w1| in
// 1/1024 units of luma, summed into Stats[0] (and the sample count into Stats[1]).
// Large values mean RIFE could not match the frames (an undetected cut, extreme motion).
Texture2D<float4> Img0 : register(t0);
Texture2D<float4> Img1 : register(t1);
StructuredBuffer<float4> Flow : register(t2);
RWByteAddressBuffer Stats : register(u0);

groupshared uint gsum;

[numthreads(16, 16, 1)]
void stats(uint3 id : SV_DispatchThreadID, uint li : SV_GroupIndex)
{
    if (li == 0) gsum = 0;
    GroupMemoryBarrierWithGroupSync();
    const int x = (int)id.x * 4 + 2, y = (int)id.y * 4 + 2;
    if (x < (int)RW && y < (int)RH)
    {
        const float4 f = Flow[(uint)y * FW + (uint)x];
        const float3 d = warp(Img0, x + f.x, y + f.y) - warp(Img1, x + f.z, y + f.w);
        const float l = abs(dot(d, float3(0.2126, 0.7152, 0.0722)));
        InterlockedAdd(gsum, (uint)(l * 1024.0 + 0.5));
    }
    GroupMemoryBarrierWithGroupSync();
    if (li == 0) Stats.InterlockedAdd(0, gsum);
}
#endif

// ------------------------------------------------------------------ analysis

#ifdef ANALYZE
// Per captured frame: a 1/8 thumbnail in three planes, luma then BT.709 Cb then Cr (all
// 0..255, 128 = grey), and the number of pixels that differ from the previous capture
// (0 means the player presented the same frame again).
Texture2D<float4> Cur : register(t0);
Texture2D<float4> Prev : register(t1);
RWStructuredBuffer<float> Thumb : register(u0);   // 3 planes of (OW, OH) = (W / 8, H / 8)
RWByteAddressBuffer Changed : register(u1);

groupshared uint gchanged;

[numthreads(8, 8, 1)]
void analyze(uint3 id : SV_DispatchThreadID, uint li : SV_GroupIndex)
{
    if (li == 0) gchanged = 0;
    GroupMemoryBarrierWithGroupSync();
    if (id.x < OW && id.y < OH)
    {
        float3 sum = 0;
        uint changed = 0;
        for (uint y = 0; y < 8; y++)
        {
            for (uint x = 0; x < 8; x++)
            {
                const int3 p = int3(id.x * 8 + x, id.y * 8 + y, 0);
                const float4 c = Cur.Load(p);
                sum += c.rgb;
                changed += any(c != Prev.Load(p)) ? 1 : 0;
            }
        }
        const float3 m = sum / 64.0;
        const float luma = dot(m, float3(0.2126, 0.7152, 0.0722));
        const uint i = id.y * OW + id.x, n = OW * OH;
        Thumb[i] = luma * 255.0;
        Thumb[n + i] = 128.0 + (m.b - luma) * (255.0 / 1.8556);
        Thumb[2 * n + i] = 128.0 + (m.r - luma) * (255.0 / 1.5748);
        InterlockedAdd(gchanged, changed);
    }
    GroupMemoryBarrierWithGroupSync();
    if (li == 0 && gchanged > 0) Changed.InterlockedAdd(0, gchanged);
}
#endif
