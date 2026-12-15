// Shared headers include this after their dependencies and undefine both
// macros at the end. HLS uses directives in function bodies. The AI Engine
// compiler needs an attribute on functions to inline them reliably.
#if defined(TAPA_TARGET_XILINX_HLS_)
#define TAPA_PRAGMA(directive) _Pragma(#directive)
#else
#define TAPA_PRAGMA(directive)
#endif
#if defined(TAPA_TARGET_AIE_)
#define TAPA_FUNC inline __attribute__((always_inline))
#else
#define TAPA_FUNC inline
#endif
