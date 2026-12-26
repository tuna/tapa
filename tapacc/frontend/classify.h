#ifndef TAPA_FRONTEND_CLASSIFY_H_
#define TAPA_FRONTEND_CLASSIFY_H_

#include <cstdint>
#include <optional>

#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/Type.h"

namespace tapa::cc {

// Structural classification of a task-parameter (or argument) type against the
// fixed set of TAPA types: a type like `tapa::mmap_wrapper` can never be
// misread by name matching.
enum class TapaKind {
  kNotTapa,  // any non-TAPA type: treated as a scalar port

  // stream interfaces (task ports)
  kIStream,
  kOStream,
  kIStreams,
  kOStreams,
  kIFrames,  // a stream read as whole frames (`tapa::iframes<T, N>`)
  kOFrames,  // a stream written as whole frames (`tapa::oframes<T, N>`)

  // stream instances (FIFOs declared inside an upper task; not ports)
  kStream,
  kStreams,

  // memory-mapped interfaces
  kMmap,
  kMmaps,
  kAsyncMmap,
  kHmap,

  // special markers
  kTask,        // tapa::task (the invoke builder)
  kSeq,         // tapa::seq
  kExecutable,  // tapa::executable
};

// The five FIFOs of an async_mmap, in HLS interface order. The task
// consumes read data and write acknowledgements and drives the other FIFOs.
enum class AsyncPayload { kAddress, kData, kResponse };
struct AsyncChannel {
  const char* name;
  AsyncPayload payload;
  bool writes;

  bool IsInput() const {
    return payload == AsyncPayload::kResponse ||
           (payload == AsyncPayload::kData && !writes);
  }
};
inline constexpr AsyncChannel kAsyncChannels[] = {
    {"read_addr", AsyncPayload::kAddress, false},
    {"read_data", AsyncPayload::kData, false},
    {"write_addr", AsyncPayload::kAddress, true},
    {"write_data", AsyncPayload::kData, true},
    {"write_resp", AsyncPayload::kResponse, true},
};

// Classify a type, peeling lvalue-references and template-parameter
// substitutions so `tapa::mmap<T>&` and a substituted `T` both reduce to the
// underlying record.
TapaKind ClassifyTapaType(clang::QualType type);

inline TapaKind ClassifyTapaType(const clang::ParmVarDecl* param) {
  return ClassifyTapaType(param->getType());
}

// The FIFO depth used for binding, channel creation and HLS pragmas.
// A stream port has no local storage.
int64_t StreamDepth(const clang::ValueDecl* decl, TapaKind kind);

// A named argument or an explicit channel subscript. A subscript can be
// dynamic or invalid, in which case it selects no fixed index.
struct NamedSource {
  const clang::ValueDecl* decl;
  TapaKind kind;
  bool indexed = false;
  std::optional<uint32_t> index = std::nullopt;
};
std::optional<NamedSource> GetNamedSource(const clang::Expr* expr);
// A close can reach the same handle through an explicit reference cast.
std::optional<NamedSource> GetStreamCloseSource(const clang::Expr* expr);

// --- category predicates (enum checks, no strings) ---

// iframes / oframes: a stream port that moves whole frames through views.
constexpr bool IsFramesPort(TapaKind k) {
  return k == TapaKind::kIFrames || k == TapaKind::kOFrames;
}
// istream / ostream, distinct from a frame or an array of ports.
constexpr bool IsSingleStreamPort(TapaKind k) {
  return k == TapaKind::kIStream || k == TapaKind::kOStream;
}
constexpr bool IsStreamArrayPort(TapaKind k) {
  return k == TapaKind::kIStreams || k == TapaKind::kOStreams;
}
// The element selected by one array subscript, or the unchanged type for
// a single argument. In particular an hmap is one handle to many regions.
constexpr TapaKind ChannelKind(TapaKind k) {
  if (k == TapaKind::kIStreams) return TapaKind::kIStream;
  if (k == TapaKind::kOStreams) return TapaKind::kOStream;
  if (k == TapaKind::kStreams) return TapaKind::kStream;
  if (k == TapaKind::kMmaps) return TapaKind::kMmap;
  return k;
}
constexpr bool IsChannelArray(TapaKind k) { return ChannelKind(k) != k; }
// Any directional stream port, including frame ports.
constexpr bool IsStreamInterface(TapaKind k) {
  return IsSingleStreamPort(ChannelKind(k)) || IsFramesPort(k);
}
constexpr bool IsInputStream(TapaKind k) {
  return ChannelKind(k) == TapaKind::kIStream || k == TapaKind::kIFrames;
}
// stream / streams (a FIFO *instance*, declared inside an upper task).
constexpr bool IsStreamInstance(TapaKind k) {
  return ChannelKind(k) == TapaKind::kStream;
}
constexpr bool IsStream(TapaKind k) {
  return IsStreamInterface(k) || IsStreamInstance(k);
}
// mmap / mmaps / async_mmap / hmap.
constexpr bool IsMmapInterface(TapaKind k) {
  return ChannelKind(k) == TapaKind::kMmap || k == TapaKind::kAsyncMmap ||
         k == TapaKind::kHmap;
}
constexpr bool IsAsyncMmap(TapaKind k) { return k == TapaKind::kAsyncMmap; }
// mmaps / hmap (the array forms of mmap interfaces).
constexpr bool IsMmapArray(TapaKind k) {
  return k == TapaKind::kMmaps || k == TapaKind::kHmap;
}

// The unqualified C++ spelling of a TAPA record, or "?" for kNotTapa.
const char* TapaTypeName(TapaKind kind);

// The canonical serialized category ("cat") for a port/arg, e.g. "istream",
// "mmap", "scalar". Centralized with the enum; the values are the stable
// `ArgCategory` strings the graph schema keeps regardless of the tapa-ir
// rename.
const char* TapaKindCat(TapaKind k);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_CLASSIFY_H_
