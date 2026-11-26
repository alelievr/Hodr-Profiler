// Shared declarations for every memcal kernel (included after #version).
#extension GL_ARB_shader_clock : require
#extension GL_ARB_gpu_shader_int64 : require
#extension GL_NV_shader_sm_builtins : require
#extension GL_GOOGLE_include_directive : require

// One push-constant block for all measuring kernels; a..d are kernel specific.
layout(push_constant) uniform PC {
    uint start;   // chain start (word index / packed coords)
    uint iters;   // measured iterations (0 = warm-only dispatch)
    uint warm_n;  // nodes to touch in the warm phase
    uint slot;    // result slot index
    uint a;
    uint b;
    uint c;
    uint d;
} pc;

// 8 uints per result slot:
// [0,1] measured cycles (clockARB lo/hi), [2] final chain value, [3] SM id of the measuring thread,
// [4] iterations done, [5] sink (keeps warm loads alive), [6] warp id, [7] magic 0xC0FFEE
layout(std430, binding = 7) buffer Results { uint res[]; };

void write_result(uint64_t cycles, uint final_value, uint iters_done) {
    uint o = pc.slot * 8u;
    res[o + 0u] = uint(cycles & 0xffffffffUL);
    res[o + 1u] = uint(cycles >> 32);
    res[o + 2u] = final_value;
    res[o + 3u] = gl_SMIDNV;
    res[o + 4u] = iters_done;
    res[o + 6u] = gl_WarpIDNV;
    res[o + 7u] = 0xC0FFEEu;
}

// Texture chain node layout (shared with src/workload.rs `tex_coord`): node n of a case lives in the
// 8x8-texel block (gx0 + n % gw, gy0 + n / gw) of the case's region; inside the block its 2x2 quad
// is at a hashed position (16 choices) so that node addresses vary in every low address bit (a fixed
// in-block offset aliases cache sets and shrinks the apparent cache capacity 4x).
uint quad_of(uint n, uint seed) {
    uint h = (n * 0x9E3779B1u) ^ seed;
    h ^= h >> 15;
    h *= 0x2C1B3C6Du;
    h ^= h >> 12;
    return h & 15u;
}
uvec2 tex_coord(uint n, uint seed, uint gw, uint origin) {
    uint q = quad_of(n, seed);
    uint gx = (origin & 0xffffu) + n % gw, gy = (origin >> 16) + n / gw;
    return uvec2(gx * 8u + 2u * (q & 3u), gy * 8u + 2u * (q >> 2));
}
