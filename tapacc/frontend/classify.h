#ifndef TAPA_FRONTEND_CLASSIFY_H_
#define TAPA_FRONTEND_CLASSIFY_H_

#include <cstdint>
#include <optional>

#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/Type.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/Support/Casting.h"

namespace tapa::cc {

// Generate each record's kind, exact spelling and per-channel kind from
// the same list. Only a subscriptable array changes kind on selection.
// An hmap remains a single handle to several regions.
#define TAPACC_RECORDS(X)                 \
  X(kNotTapa, "?", kNotTapa)              \
  X(kIStream, "istream", kIStream)        \
  X(kOStream, "ostream", kOStream)        \
  X(kIStreams, "istreams", kIStream)      \
  X(kOStreams, "ostreams", kOStream)      \
  X(kIFrames, "iframes", kIFrames)        \
  X(kOFrames, "oframes", kOFrames)        \
  X(kStream, "stream", kStream)           \
  X(kStreams, "streams", kStream)         \
  X(kMmap, "mmap", kMmap)                 \
  X(kMmaps, "mmaps", kMmap)               \
  X(kAsyncMmap, "async_mmap", kAsyncMmap) \
  X(kHmap, "hmap", kHmap)                 \
  X(kTask, "task", kTask)                 \
  X(kSeq, "seq", kSeq)                    \
  X(kExecutable, "executable", kExecutable)

#define TAPACC_KIND(kind, spelling, channel) kind,
enum class TapaKind { TAPACC_RECORDS(TAPACC_KIND) };
#undef TAPACC_KIND

namespace detail {

struct TapaRecord {
  TapaKind kind;
  llvm::StringLiteral spelling;
  TapaKind channel;
};
#define TAPACC_RECORD(kind, spelling, channel) \
  {TapaKind::kind, spelling, TapaKind::channel},
inline constexpr TapaRecord kRecords[] = {TAPACC_RECORDS(TAPACC_RECORD)};
#undef TAPACC_RECORD
#undef TAPACC_RECORDS

constexpr const TapaRecord& Record(TapaKind kind) {
  return kRecords[static_cast<unsigned>(kind)];
}

}  // namespace detail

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

// An invoke needs one declaration. A close can reach either arm of a
// runtime choice, so keep the subscript until its array is known.
struct NamedSource {
  const clang::Expr* object;
  TapaKind kind;
  bool copied_array = false;
  const clang::Expr* subscript = nullptr;

  const clang::ValueDecl* Declaration() const {
    const auto* ref = llvm::dyn_cast<clang::DeclRefExpr>(object);
    return ref ? ref->getDecl() : nullptr;
  }
};
std::optional<uint32_t> FixedLane(const clang::Expr* array,
                                  const clang::Expr* subscript,
                                  const clang::ASTContext& ctx);
// Binding a channel or host override can require calls and construction.
bool IsBindingOperation(const clang::Expr* expr, const clang::ASTContext& ctx);
// Sequences and stream references follow the same C++ forwarding forms.
const clang::Expr* Referent(const clang::Expr* expr,
                            const clang::ASTContext& ctx);
// Pass the context to follow stream copies and selections in arguments,
// initializers and closes. Other arguments use direct names or constants.
std::optional<NamedSource> GetNamedSource(
    const clang::Expr* expr, const clang::ASTContext* ctx = nullptr,
    bool receiver = false);

// --- category predicates (enum checks, no strings) ---

// iframes / oframes: a stream port that moves whole frames through views.
constexpr bool IsFramesPort(TapaKind k) {
  return k == TapaKind::kIFrames || k == TapaKind::kOFrames;
}
// istream / ostream, distinct from a frame or an array of ports.
constexpr bool IsSingleStreamPort(TapaKind k) {
  return k == TapaKind::kIStream || k == TapaKind::kOStream;
}
constexpr TapaKind ChannelKind(TapaKind k) { return detail::Record(k).channel; }
constexpr bool IsChannelArray(TapaKind k) { return ChannelKind(k) != k; }
constexpr bool IsStreamArrayPort(TapaKind k) {
  return IsChannelArray(k) && IsSingleStreamPort(ChannelKind(k));
}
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
bool HasStreamParameter(const clang::FunctionDecl* func);
inline bool IsClose(llvm::StringRef op) {
  return op == "close" || op == "try_close";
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
constexpr const char* TapaTypeName(TapaKind kind) {
  return detail::Record(kind).spelling.data();
}

// The canonical serialized category ("cat") for a port/arg, e.g. "istream",
// "mmap", "scalar". Centralized with the enum; the values are the stable
// `ArgCategory` strings the graph schema keeps regardless of the tapa-ir
// rename.
const char* TapaKindCat(TapaKind k);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_CLASSIFY_H_
