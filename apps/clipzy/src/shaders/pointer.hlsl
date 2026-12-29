// Draws the mouse pointer over the captured screen (pointer_overlay.rs).
//
// The compiled .cso files next to this one are embedded in clipzy, so nothing
// compiles shaders at run time. After changing this file, rebuild them with the
// Windows SDK compiler:
//   fxc /T vs_4_0 /O3 /E vs_main    /Fo pointer_vs.cso    pointer.hlsl
//   fxc /T ps_4_0 /O3 /E ps_blend   /Fo pointer_blend.cso pointer.hlsl
//   fxc /T ps_4_0 /O3 /E ps_logic   /Fo pointer_logic.cso pointer.hlsl

Texture2D<float4> pointer_image : register(t0);
Texture2D<float4> background : register(t1);

struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

// One triangle that covers the viewport, which has the size of the pointer.
Vertex vs_main(uint id : SV_VertexID) {
    Vertex vertex;
    vertex.uv = float2((id << 1) & 2, id & 2);
    vertex.position = float4(vertex.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return vertex;
}

int3 texel(float2 uv) {
    uint width, height;
    pointer_image.GetDimensions(width, height);
    return int3(int2(uv * float2(width, height)), 0);
}

// Ordinary pointers: color with transparency.
float4 ps_blend(Vertex vertex) : SV_Target {
    int3 at = texel(vertex.uv);
    float4 color = pointer_image.Load(at);
    return float4(lerp(background.Load(at).rgb, color.rgb, color.a), 1);
}

// Pointers that invert the screen, such as the text cursor:
// screen AND alpha, then XOR color.
float4 ps_logic(Vertex vertex) : SV_Target {
    int3 at = texel(vertex.uv);
    uint4 pointer = uint4(round(pointer_image.Load(at) * 255));
    uint3 screen = uint3(round(background.Load(at).rgb * 255));
    return float4(((screen & pointer.aaa) ^ pointer.rgb) / 255.0, 1);
}
