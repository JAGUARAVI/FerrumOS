#!/usr/bin/env python3
"""Emit the minimal SPIR-V 1.0 compute shader used by Vulkan V1.

The host in this workspace has no glslang/glslc/spirv-as, so the module is
assembled here from the SPIR-V binary grammar.  The shader is deliberately
small enough to audit:

    #version 450
    layout(local_size_x = 64) in;
    layout(std430, binding = 0) buffer Buf { uint data[]; };
    void main() {
        uint i = gl_GlobalInvocationID.x;
        data[i] = i * 2654435761u + SEED;
    }

The 64-invocation dispatch always covers exactly 64 u32 words, so no bounds
check is needed.  Two seeds produce two independently verifiable patterns.

SPIR-V 1.0, Logical/GLSL450 addressing, StorageBuffer, one runtime array.
No debug names, no decorations beyond Block/ArrayStride/BuiltIn/
DescriptorSet/Binding.
"""
from __future__ import annotations

import argparse
import struct

MAGIC = 0x07230203
VERSION = 0x00010000  # SPIR-V 1.0
GENERATOR = 0

# opcodes
CAPABILITY = 17
MEMORY_MODEL = 14
ENTRY_POINT = 15
EXECUTION_MODE = 16
DECORATE = 71
MEMBER_DECORATE = 72
TYPE_VOID = 19
TYPE_INT = 21
TYPE_VECTOR = 23
TYPE_RUNTIME_ARRAY = 29
TYPE_STRUCT = 30
TYPE_POINTER = 32
TYPE_FUNCTION = 33
CONSTANT = 43
VARIABLE = 59
LOAD = 61
STORE = 62
ACCESS_CHAIN = 65
COMPOSITE_EXTRACT = 81
IMUL = 132
IADD = 128
FUNCTION = 54
FUNCTION_END = 56
LABEL = 248
RETURN = 253

# ids
VOID, FN, UINT, C0, CK, CSEED = 1, 2, 3, 4, 5, 6
PTR_UINT, RTARR, BLOCK, PTR_BLOCK = 7, 8, 9, 10
PTR_V3UINT, V3UINT = 11, 12
GID, BUF, MAIN, LABEL_ID = 13, 14, 15, 16
G, I, MUL, VAL, PTR = 17, 18, 19, 20, 21
INT, CINT0 = 22, 23
BOUND = 24

# Vulkan 1.0 / SPIR-V 1.0 uses Uniform + BufferBlock for storage buffers.
# StorageBuffer(12) requires SPV_KHR_storage_buffer_storage_class, which the
# guests' consumer does not need to advertise.
UNIFORM = 2
INPUT = 1
GL_COMPUTE = 5
LOCAL_SIZE = 17
DECOR_BUFFER_BLOCK = 3
DECOR_ARRAY_STRIDE = 6
DECOR_BUILTIN = 11
DECOR_BINDING = 33
DECOR_DESCRIPTOR_SET = 34
DECOR_OFFSET = 35
BUILTIN_GLOBAL_INVOCATION_ID = 28


def inst(op: int, *operands: int) -> list[int]:
    return [((len(operands) + 1) << 16) | op, *operands]


def string_words(s: str) -> list[int]:
    data = s.encode("ascii") + b"\0"
    data += b"\0" * ((-len(data)) % 4)
    return list(struct.unpack(f"<{len(data) // 4}I", data))


def emit(seed: int, k: int = 2654435761, local_size: int = 64) -> bytes:
    seed &= 0xFFFFFFFF
    k &= 0xFFFFFFFF
    if local_size <= 0 or local_size > 1024:
        raise ValueError("local_size must be 1..1024")
    words: list[int] = [MAGIC, VERSION, GENERATOR, BOUND, 0]

    words += inst(CAPABILITY, 1)              # Shader
    words += inst(MEMORY_MODEL, 0, 1)         # Logical, GLSL450
    words += inst(ENTRY_POINT, GL_COMPUTE, MAIN, *string_words("main"), GID)
    words += inst(EXECUTION_MODE, MAIN, LOCAL_SIZE, local_size, 1, 1)

    words += inst(DECORATE, RTARR, DECOR_ARRAY_STRIDE, 4)
    words += inst(MEMBER_DECORATE, BLOCK, 0, DECOR_OFFSET, 0)
    words += inst(DECORATE, BLOCK, DECOR_BUFFER_BLOCK)
    words += inst(DECORATE, GID, DECOR_BUILTIN, BUILTIN_GLOBAL_INVOCATION_ID)
    words += inst(DECORATE, BUF, DECOR_DESCRIPTOR_SET, 0)
    words += inst(DECORATE, BUF, DECOR_BINDING, 0)

    words += inst(TYPE_VOID, VOID)
    words += inst(TYPE_FUNCTION, FN, VOID)
    words += inst(TYPE_INT, UINT, 32, 0)
    words += inst(TYPE_INT, INT, 32, 1)
    words += inst(CONSTANT, UINT, C0, 0)
    words += inst(CONSTANT, INT, CINT0, 0)
    words += inst(CONSTANT, UINT, CK, k)
    words += inst(CONSTANT, UINT, CSEED, seed)
    words += inst(TYPE_POINTER, PTR_UINT, UNIFORM, UINT)
    words += inst(TYPE_RUNTIME_ARRAY, RTARR, UINT)
    words += inst(TYPE_STRUCT, BLOCK, RTARR)
    words += inst(TYPE_POINTER, PTR_BLOCK, UNIFORM, BLOCK)
    words += inst(TYPE_VECTOR, V3UINT, UINT, 3)
    words += inst(TYPE_POINTER, PTR_V3UINT, INPUT, V3UINT)
    words += inst(VARIABLE, PTR_V3UINT, GID, INPUT)
    words += inst(VARIABLE, PTR_BLOCK, BUF, UNIFORM)

    words += inst(FUNCTION, VOID, MAIN, 0, FN)
    words += inst(LABEL, LABEL_ID)
    words += inst(LOAD, V3UINT, G, GID)
    words += inst(COMPOSITE_EXTRACT, UINT, I, G, 0)
    words += inst(IMUL, UINT, MUL, I, CK)
    words += inst(IADD, UINT, VAL, MUL, CSEED)
    words += inst(ACCESS_CHAIN, PTR_UINT, PTR, BUF, CINT0, I)
    words += inst(STORE, PTR, VAL)
    words += inst(RETURN)
    words += inst(FUNCTION_END)
    return struct.pack(f"<{len(words)}I", *words)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--seed", type=lambda s: int(s, 0), required=True)
    ap.add_argument("--local-size", type=int, default=64)
    ap.add_argument("--out", required=True)
    ap.add_argument("--print-words", action="store_true")
    args = ap.parse_args()
    blob = emit(args.seed, local_size=args.local_size)
    with open(args.out, "wb") as f:
        f.write(blob)
    if args.print_words:
        for i in range(0, len(blob), 16):
            print(blob[i:i + 16].hex())
    print(f"spirv-compute: wrote {len(blob)} bytes seed={args.seed & 0xFFFFFFFF:#x} -> {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
