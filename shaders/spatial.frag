// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

#version 450
// Sample the bound texture and apply the premultiplied tint —
// surface billboards pass tint=(a,a,a,a) for wp_alpha_modifier
// parity with the 2D path; solid quads bind a shared 1×1 white
// texture so tint IS the colour (already premultiplied).
layout(location = 0) in vec2 uv_in;
layout(location = 0) out vec4 color;
layout(binding = 0) uniform texture2D tex;
layout(binding = 1) uniform sampler smp;
// Same block layout as the vertex stage — mvp/uv pad out the
// first 80 bytes so `tint` lands at offset 80.
layout(push_constant) uniform Push {
    mat4 mvp;
    vec4 uv;
    vec4 tint;
} p;

void main() {
    color = texture(sampler2D(tex, smp), uv_in) * p.tint;
}
