// Scales the screen and converts it to NV12 for the encoder (nv12_shader.rs).
//
// One draw per plane: brightness at full size, color at half size. The result is
// BT.709 with studio range, which is what the encoded stream declares.
//
// The compiled .cso files next to this one are embedded in clipzy. After
// changing this file, rebuild them with the Windows SDK compiler:
//   fxc /T vs_4_0 /O3 /E vs_main         /Fo nv12_vs.cso           nv12.hlsl
//   fxc /T ps_4_0 /O3 /E ps_luma         /Fo nv12_luma.cso         nv12.hlsl
//   fxc /T ps_4_0 /O3 /E ps_chroma       /Fo nv12_chroma.cso       nv12.hlsl
//   fxc /T ps_4_0 /O3 /E ps_luma_small   /Fo nv12_luma_small.cso   nv12.hlsl
//   fxc /T ps_4_0 /O3 /E ps_chroma_small /Fo nv12_chroma_small.cso nv12.hlsl

Texture2D<float4> screen : register(t0);
SamplerState bilinear : register(s0);

struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

// One triangle that covers the viewport.
Vertex vs_main(uint id : SV_VertexID) {
    Vertex vertex;
    vertex.uv = float2((id << 1) & 2, id & 2);
    vertex.position = float4(vertex.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return vertex;
}

static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

float to_luma(float3 color) {
    return (16.0 + 219.0 * dot(color, LUMA)) / 255.0;
}

float2 to_chroma(float3 color) {
    float luma = dot(color, LUMA);
    return (128.0 + 224.0 * (color.br - luma) / float2(1.8556, 1.5748)) / 255.0;
}

// Size of one output pixel in texture coordinates.
float2 pixel_size(float2 uv) {
    return float2(ddx(uv.x), ddy(uv.y));
}

// Average of the area `size` around `center`, from four bilinear reads.
float3 area(float2 center, float2 size) {
    float2 d = size * 0.25;
    return 0.25 * (screen.Sample(bilinear, center - d).rgb
                 + screen.Sample(bilinear, center + d).rgb
                 + screen.Sample(bilinear, center + float2(d.x, -d.y)).rgb
                 + screen.Sample(bilinear, center + float2(-d.x, d.y)).rgb);
}

// Any size down to half of the source.
float ps_luma(Vertex vertex) : SV_Target {
    return to_luma(screen.Sample(bilinear, vertex.uv).rgb);
}

// Less than half: a single read would skip pixels and make fine detail flicker.
float ps_luma_small(Vertex vertex) : SV_Target {
    return to_luma(area(vertex.uv, pixel_size(vertex.uv)));
}

// H.264 places each color sample on the left column of its 2x2 pixels, so the
// reads are centered a quarter of a color pixel to the left.
float2 ps_chroma(Vertex vertex) : SV_Target {
    float2 half_pixel = float2(pixel_size(vertex.uv).x * 0.5, 0);
    return to_chroma(0.5 * (screen.Sample(bilinear, vertex.uv).rgb
                          + screen.Sample(bilinear, vertex.uv - half_pixel).rgb));
}

float2 ps_chroma_small(Vertex vertex) : SV_Target {
    float2 size = pixel_size(vertex.uv);
    return to_chroma(area(vertex.uv - float2(size.x * 0.25, 0), size));
}
