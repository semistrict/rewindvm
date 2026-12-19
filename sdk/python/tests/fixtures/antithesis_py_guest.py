#!/usr/bin/env python3
"""Guest harness exercising official antithesis-sdk-python's libvoidstar.so ABI."""

import ctypes
import json
import os
import sys

VOIDSTAR_PATH = "/usr/lib/libvoidstar.so"


def emit(lib: ctypes.CDLL, obj: dict) -> None:
    payload = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    lib.fuzz_json_data(payload, len(payload))
    lib.fuzz_flush()


def main() -> int:
    lib = ctypes.CDLL(VOIDSTAR_PATH)
    lib.fuzz_get_random.argtypes = []
    lib.fuzz_get_random.restype = ctypes.c_uint64
    lib.fuzz_json_data.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
    lib.fuzz_json_data.restype = None
    lib.fuzz_flush.argtypes = []
    lib.fuzz_flush.restype = None
    lib.init_coverage_module.argtypes = [ctypes.c_size_t, ctypes.c_char_p]
    lib.init_coverage_module.restype = ctypes.c_size_t
    lib.notify_coverage.argtypes = [ctypes.c_size_t]
    lib.notify_coverage.restype = ctypes.c_bool

    offset = int(lib.init_coverage_module(16, b"py_guest.sym"))
    ret1 = bool(lib.notify_coverage(offset + 1))
    ret16 = bool(lib.notify_coverage(offset + 16))
    rand_val = int(lib.fuzz_get_random())

    # Catalog entry (hit=False) must be ignored.
    emit(
        lib,
        {
            "antithesis_assert": {
                "hit": False,
                "must_hit": True,
                "assert_type": "always",
                "display_type": "Always",
                "condition": False,
                "id": "py_catalog_only",
                "message": "py_catalog_only",
            }
        },
    )

    emit(
        lib,
        {
            "antithesis_assert": {
                "hit": True,
                "must_hit": True,
                "assert_type": "always",
                "display_type": "Always",
                "condition": (rand_val != 0 and not ret1 and not ret16),
                "id": "py_libvoidstar_ok",
                "message": "py_libvoidstar_ok",
                "details": {"rand": rand_val, "offset": offset},
            }
        },
    )

    emit(
        lib,
        {
            "antithesis_setup": {
                "status": "complete",
                "details": {"lang": "python"},
            }
        },
    )

    if os.environ.get("FAIL_UNREACHABLE") == "1":
        emit(
            lib,
            {
                "antithesis_assert": {
                    "hit": True,
                    "must_hit": False,
                    "assert_type": "reachability",
                    "display_type": "Unreachable",
                    "condition": False,
                    "id": "py_unreachable",
                    "message": "py_unreachable",
                    "details": {"reason": "triggered"},
                }
            },
        )

    return 0


if __name__ == "__main__":
    sys.exit(main())
