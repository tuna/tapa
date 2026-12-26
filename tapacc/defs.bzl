"""C++ libraries and tests for the Clang-based frontend."""

load("@rules_cc//cc:defs.bzl", "cc_library", "cc_test")

# Compile Clang components without RTTI to match LLVM.
TAPACC_COPTS = ["-fno-rtti"]

CLANG_TOOLING = "@tapa-llvm-project//clang:tooling"

def tapacc_library(name, deps = [], external_deps = [CLANG_TOOLING], srcs = None, hdrs = None, **kwargs):
    """Build a Clang component, normally one source and its matching header."""
    cc_library(
        name = name,
        srcs = [name + ".cpp"] if srcs == None else srcs,
        hdrs = [name + ".h"] if hdrs == None else hdrs,
        copts = TAPACC_COPTS,
        deps = deps + external_deps,
        **kwargs
    )

def tapacc_test(name, deps, external_deps = [CLANG_TOOLING], **kwargs):
    """Link local code, GoogleTest and the test's external libraries in order."""
    cc_test(
        name = name,
        srcs = [name + ".cpp"],
        copts = TAPACC_COPTS,
        deps = deps + [
            "@googletest//:gtest",
            "@googletest//:gtest_main",
        ] + external_deps,
        **kwargs
    )
