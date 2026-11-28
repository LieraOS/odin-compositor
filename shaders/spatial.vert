// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

#version 450
// odin spatial quad vertex shader — six vertices generated from
// gl_VertexIndex; the full model-view-projection matrix maps the
// unit quad (0,0)-(1,1) straight into clip space, uv rect and a
// premultiplied tint ride the same push block.
layout(push_constant) uniform Push {
    mat4 mvp;   // unit quad → clip
    vec4 uv;    // u0,v0,u1,v1 texel space
    vec4 tint;  // premultiplied multiplier (frag stage)
} p;

layout(location = 0) out vec2 uv_out;

void main() {
    const vec2 quad[6] = vec2[](
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
        vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0));
    vec2 c = quad[gl_VertexIndex];
    gl_Position = p.mvp * vec4(c, 0.0, 1.0);
    uv_out = mix(p.uv.xy, p.uv.zw, c);
}
