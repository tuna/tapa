#include "ports.h"

#include <cstdint>
#include <limits>
#include <optional>
#include <string>
#include <utility>

#include "clang/AST/Attr.h"
#include "clang/Basic/Diagnostic.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

// An integral template argument at `idx`, which the task graph records in
// 32 bits, or nullopt when the argument is absent. One that does not fit is
// an error rather than a wrapped value.
std::optional<uint32_t> IntArg(const clang::ASTContext& ctx,
                               const clang::ParmVarDecl* param, unsigned idx,
                               const char* what) {
  const auto n = IntTemplateArg(param->getType(), idx);
  if (!n) return std::nullopt;
  if (*n < 0 || *n > std::numeric_limits<uint32_t>::max()) {
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error, param->getLocation(),
                     "parameter '%0' has %1 %2; the task graph records it in "
                     "32 bits")
        << param->getNameAsString() << what << std::to_string(*n);
    return std::nullopt;
  }
  return static_cast<uint32_t>(*n);
}

// Stream channels and async_mmap have connection identity. Other memory
// interfaces are pointer-like handles, passed by value like scalars.
void CheckParamShape(const clang::ASTContext& ctx,
                     const clang::ParmVarDecl* param, TapaKind kind) {
  const auto type = param->getType();
  const auto loc = param->getLocation();
  constexpr auto error = clang::DiagnosticsEngine::Error;
  if (IsStreamInterface(kind) || IsAsyncMmap(kind)) {
    if (!type->isLValueReferenceType()) {
      ReportCustomDiag(ctx, error, loc,
                       "tapa::%0 parameter '%1' must be passed by reference")
          << TapaTypeName(kind) << param->getNameAsString();
    }
  } else if (IsStreamInstance(kind)) {
    // A channel has no direction. Treating it as a scalar would bind it to
    // the s_axilite control bundle and fail only much later in Vitis HLS.
    const bool array = kind == TapaKind::kStreams;
    ReportCustomDiag(ctx, error, loc,
                     "tapa::%0 parameter '%1' declares a channel rather than a "
                     "port; a task reads a channel through tapa::%2 and writes "
                     "one through tapa::%3. tapa::%0 belongs in the body of an "
                     "upper task, where it connects two invocations")
        << TapaTypeName(kind) << param->getNameAsString()
        << (array ? "istreams" : "istream") << (array ? "ostreams" : "ostream");
  } else if (IsMmapInterface(kind)) {
    if (type->isReferenceType()) {
      ReportCustomDiag(ctx, error, loc,
                       "tapa::%0 parameter '%1' must be passed by value "
                       "(not by reference)")
          << TapaTypeName(kind) << param->getNameAsString();
    }
  } else if (type.getNonReferenceType()->isPointerType()) {
    ReportCustomDiag(ctx, error, loc,
                     "raw pointer task parameter '%0' is not a TAPA memory "
                     "port; use tapa::mmap<T> by value for off-chip memory")
        << param->getNameAsString();
  } else if (type->isReferenceType()) {
    ReportCustomDiag(ctx, error, loc,
                     "scalar task parameter '%0' must be passed by value "
                     "(not by reference)")
        << param->getNameAsString();
  }
}

}  // namespace

std::vector<Port> BuildPorts(const clang::ASTContext& ctx,
                             const clang::FunctionDecl* task) {
  // Ports as the parameters spell them; the AI Engine knobs are read later,
  // once the task's target is known.
  std::vector<Port> ports;
  for (const clang::ParmVarDecl* param : task->parameters()) {
    const TapaKind kind = ClassifyTapaType(param);
    CheckParamShape(ctx, param, kind);
    const std::string name = param->getNameAsString();
    if (name.empty()) {
      // A port is known by its parameter's name, in the graph and in the
      // vendor's RTL alike.
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "parameter %0 of task '%1' has no name; every task "
                       "parameter is a port, which its name identifies")
          << std::to_string(param->getFunctionScopeIndex() + 1)
          << task->getNameAsString();
    }
    if (IsStreamInterface(kind)) {
      Port port{name, kind, ElementTypeName(param), StreamElementWidth(param)};
      if (IsStreamArrayPort(kind)) {
        port.chan_count = IntArg(ctx, param, 1, "channel count");
      } else if (IsFramesPort(kind)) {
        port.frame = IntArg(ctx, param, 1, "frame size");
      }
      ports.push_back(std::move(port));
      continue;
    }
    if (!IsMmapInterface(kind)) {
      // Scalar: the parameter's own type and width, spelled as C++ spells it.
      ports.push_back(
          Port{name, TapaKind::kNotTapa,
               param->getType().getAsString(ctx.getPrintingPolicy()),
               ScalarWidth(ctx, param->getType())});
      continue;
    }

    // A memory port's width is its element's, which only a complete type
    // has. A task taking tapa::mmap<T> may see T only declared.
    const std::string elem = ElementTypeName(param);
    const auto* arg = GetTemplateArg(param->getType(), 0);
    uint32_t width = 0;
    if (arg != nullptr && arg->getKind() == clang::TemplateArgument::Type &&
        arg->getAsType()->isIncompleteType()) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "element type '%0' of memory parameter '%1' is "
                       "incomplete where task '%2' is defined; the port's "
                       "width is the element's, so define the type there")
          << elem << name << task->getNameAsString();
    } else {
      width = ElementWidth(param);
    }
    if (kind == TapaKind::kMmaps) {
      // Expand to one mmap port per channel.
      const uint32_t n = IntArg(ctx, param, 1, "channel count").value_or(0);
      for (uint32_t i = 0; i < n; ++i) {
        ports.push_back(Port{ArrayNameAt(name, static_cast<int>(i)),
                             TapaKind::kMmap, elem + "*", width});
      }
    } else {
      Port port{name, kind, elem + "*", width};
      if (kind == TapaKind::kHmap) {
        port.chan_count = IntArg(ctx, param, 1, "chan_count");
        port.chan_size = IntArg(ctx, param, 2, "chan_size");
      }
      ports.push_back(std::move(port));
    }
  }
  return ports;
}

void ReadFrameAttrs(const clang::ASTContext& ctx, TaskModel& task) {
  // A declaration can rename or omit a parameter. Resolve attributes by
  // position before looking up the definition's port (mmaps may expand).
  const auto port_at = [&](unsigned index) {
    return FindPort(task, task.def->getParamDecl(index)->getNameAsString());
  };
  for (const auto& [index, slots] : task.rings) {
    if (Port* port = port_at(index)) port->ring = slots;
  }
  const bool leaf = task.level == TaskLevel::kLower;
  for (const clang::FunctionDecl* decl : task.def->redecls()) {
    for (const clang::ParmVarDecl* param : decl->parameters()) {
      const TapaKind kind = ClassifyTapaType(param);
      if (IsFramesPort(kind) && decl == task.def && !leaf) {
        ReportCustomDiag(
            ctx, clang::DiagnosticsEngine::Error, param->getLocation(),
            "tapa::%0 parameter '%1' of upper task '%2': a frame port "
            "belongs to a leaf task, and its stream to the task "
            "that invokes it")
            << TapaTypeName(kind) << param->getNameAsString() << task.name;
      }
      const auto* frame = param->getAttr<clang::TapaFrameAttr>();
      if (frame == nullptr) continue;
      if (!leaf || !IsSingleStreamPort(kind) || frame->getSize() <= 0) {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         frame->getLocation(),
                         "[[tapa::frame(N)]] needs a positive N on a "
                         "tapa::istream or tapa::ostream parameter of a leaf "
                         "task ('%0' of task '%1')")
            << param->getNameAsString() << task.name;
      } else if (Port* port = port_at(param->getFunctionScopeIndex())) {
        port->frame = static_cast<uint32_t>(frame->getSize());
      }
    }
  }
}

}  // namespace tapa::cc
