#ifndef TAPA_FRONTEND_INVOKE_PARSER_H_
#define TAPA_FRONTEND_INVOKE_PARSER_H_

#include <algorithm>
#include <array>
#include <cstdint>
#include <optional>
#include <set>
#include <string>
#include <variant>

#include "clang/AST/ASTContext.h"
#include "clang/AST/ExprCXX.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SmallVector.h"

#include "discover.h"
#include "program.h"

namespace tapa::cc {

// Store bindings in child-port order. Names and host executables can
// shift the source positions between TUs. Only replay needs the original
// expressions for type checks and diagnostics.
struct InvokeArguments {
  // The graph owns each local spelling once. The same name identifies
  // its declaration or copied array cursor across translation units.
  using Names = std::set<std::string>;

  // The two ends of a stream array advance independently. A sequence
  // or memory array only needs the first counter.
  struct Positions {
    using Key = std::pair<const clang::ValueDecl*, const clang::DeclContext*>;
    llvm::SmallDenseMap<Key, std::array<uint64_t, 2>> next;
    const clang::DeclContext* scope = nullptr;
    Key Cursor(const clang::ValueDecl* decl) const;
    bool Visit(const SourceFunction::Call& call);
  };
  InvokeArguments(const clang::CXXMemberCallExpr* invoke,
                  const clang::FunctionDecl* caller,
                  const clang::FunctionDecl* callee, Positions& positions,
                  Names& names);

  // A parent parameter is identified by position, a local channel by its
  // declaration in the upper body. A fixed lane belongs to that endpoint.
  // Only a whole array handed out in order needs a cursor. References share
  // the original cursor, while a copied handle advances independently.
  struct Named {
    using Declaration = std::variant<unsigned, const std::string*>;
    Declaration declaration;
    uint32_t first = 0, stride = 0;
    const std::string* cursor = nullptr;
    bool temporary = false;
    bool indexed = false;
    bool compatible = true;
    std::optional<uint32_t>
        channels;  // Present for arrays, including empty ones.
    int64_t depth = 0;
    // Set once the owner validates this source. All replicas borrow the
    // same spelling, independent of its name in another translation unit.
    const std::string* base = nullptr;
    std::optional<uint32_t> IndexAt(uint32_t replica, uint32_t lane) const {
      if (indexed) return first;
      if (!channels.value_or(0)) return std::nullopt;
      return (first + uint64_t{replica} * stride + lane) % *channels;
    }
    std::string NameAt(uint32_t replica, uint32_t lane) const {
      if (auto index = IndexAt(replica, lane))
        return ArrayNameAt(*base, *index);
      return *base;
    }
    const unsigned* parameter() const {
      return std::get_if<unsigned>(&declaration);
    }
    bool operator==(const Named& other) const {
      return declaration == other.declaration && indexed == other.indexed &&
             first == other.first && stride == other.stride &&
             cursor == other.cursor && temporary == other.temporary &&
             channels == other.channels && compatible == other.compatible &&
             depth == other.depth;
    }
  };
  struct Sequence {
    int64_t first;
    unsigned stride = 1;
    bool operator==(const Sequence& other) const {
      return first == other.first && stride == other.stride;
    }
  };
  struct Constant {
    uint64_t width;
    llvm::SmallVector<Sequence, 1> sequences;
    // One entry for a literal, one per checked lane for a sequence.
    llvm::SmallVector<std::optional<uint64_t>, 1> bits = {};
    bool Fits() const { return width && width <= 64; }
    bool operator==(const Constant& other) const {
      // Only literals have fixed bits. Compare sequences at the child port.
      return width == other.width &&
             (!Fits() || (sequences.empty() == other.sequences.empty() &&
                          (!sequences.empty() || bits == other.bits)));
    }
  };
  // Each failure refers to one static diagnostic. Compare its identity
  // across TUs without retaining Clang diagnostic IDs or source locations.
  struct Error;
  using Binding = std::variant<const Error*, Named, Constant>;

  int64_t step = 0;
  // An explicit repeat count names each lane, even the only lane.
  std::optional<int64_t> repeat;
  // Empty and omitted names agree. An unsupported expression is distinct.
  std::variant<std::monostate, std::string, const Error*> name;
  llvm::SmallVector<Binding, 0> ports;
  // The host loops over [0, n) for both named and unnamed replicas.
  int64_t Count() const { return std::max<int64_t>(0, repeat.value_or(1)); }
  bool operator==(const InvokeArguments& other) const {
    return step == other.step && repeat == other.repeat && name == other.name &&
           ports == other.ports;
  }
};

// A child port binds to a named source in the parent or to the bits
// of an integer constant converted to the child port type.
struct ConstantArg {
  uint64_t value;
  uint32_t width;
};

// Each replica borrows the call's checked bindings and selects a lane.
// A fatal diagnostic leaves only the completed prefix of the formal ports.
struct Instance {
  const InvokeArguments& invoke;
  llvm::ArrayRef<Port> ports;
  uint32_t lane, position;
  template <class Emit>
  void Bindings(Emit emit) const {
    for (const auto& [formal, binding] : llvm::zip(ports, invoke.ports)) {
      const auto kind = ChannelKind(formal.kind);
      if (const auto* named = std::get_if<InvokeArguments::Named>(&binding)) {
        if (!named->base) continue;
        for (uint32_t i = 0; i < formal.ArgumentCount(); ++i)
          emit(formal.NameAt(i), kind, named->NameAt(lane, i));
      } else if (const auto* value =
                     std::get_if<InvokeArguments::Constant>(&binding)) {
        if (IsMmapInterface(kind) || IsStreamInterface(kind)) continue;
        const auto bits = value->bits[value->sequences.empty() ? 0 : lane];
        if (bits)
          emit(formal.name, kind,
               ConstantArg{*bits, static_cast<uint32_t>(value->width)});
      }
    }
  }
  int64_t Step() const {
    return invoke.step;
  }  // join=0, detach=-1, sequential>=1
  std::optional<std::string> Name() const;
};

struct SourceFunction;
// Only the first direct tapa::task statement describes hardware. Check
// every definition, including those whose bodies become identical shells.
void DiagnoseTaskBody(const SourceFunction& function);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_INVOKE_PARSER_H_
