#include "ports.h"

#include <cstdint>
#include <string>
#include <utility>

#include "clang/AST/Attr.h"
#include "clang/Basic/Diagnostic.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
#include "names.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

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
    const std::string name = TaskPortName(param);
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
    const bool stream = IsStreamInterface(kind);
    const bool memory = IsMmapInterface(kind);
    const bool scalar = !stream && !memory;
    const std::string elem =
        scalar ? param->getType().getAsString(ctx.getPrintingPolicy())
               : ElementTypeName(param);
    const uint64_t bits = scalar   ? ScalarWidth(ctx, param->getType())
                          : stream ? StreamElementWidth(param)
                                   : ElementWidth(param);
    if (!bits || bits > UINT32_MAX) {
      // A stream of arbitrary-precision integers can carry its declared
      // width even if only a declaration of its element is visible.
      if (const auto* arg =
              scalar ? nullptr : GetTemplateArg(param->getType(), 0);
          !bits && arg && arg->getKind() == clang::TemplateArgument::Type &&
          arg->getAsType()->isIncompleteType()) {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         param->getLocation(),
                         "element type '%0' of %3 parameter '%1' is "
                         "incomplete where task '%2' is defined; the port's "
                         "width is the element's, so define the type there")
            << elem << name << task->getNameAsString()
            << (stream ? "stream" : "memory");
      } else {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         param->getLocation(),
                         "type '%0' of port '%1' of task '%2' has a width "
                         "outside the task graph's range of 1 to 2^32 - 1 bits")
            << elem << name << task->getNameAsString();
      }
      continue;
    }
    const auto width = static_cast<uint32_t>(bits);
    if (kind == TapaKind::kMmaps) {
      // Expand to one mmap port per channel.
      const uint32_t n = GraphSizeArg(param, 1, "channel count").value_or(0);
      for (uint32_t i = 0; i < n; ++i) {
        ports.push_back(
            Port{ArrayNameAt(name, i), TapaKind::kMmap, elem + "*", width});
      }
      continue;
    }
    Port port{name, scalar ? TapaKind::kNotTapa : kind,
              memory ? elem + "*" : elem, width};
    if (IsStreamArrayPort(kind)) {
      port.chan_count = GraphSizeArg(param, 1, "channel count");
    } else if (IsFramesPort(kind)) {
      port.frame = GraphSizeArg(param, 1, "frame size");
    } else if (kind == TapaKind::kHmap) {
      port.chan_count = GraphSizeArg(param, 1, "chan_count");
      port.chan_size = GraphSizeArg(param, 2, "chan_size");
    }
    ports.push_back(std::move(port));
  }
  return ports;
}

void ReadFrameAttrs(const clang::ASTContext& ctx, TaskModel& task) {
  // A declaration can rename or omit a parameter. Resolve attributes by
  // position before looking up the definition's port (mmaps may expand).
  const auto port_at = [&](unsigned index) {
    return FindPort(task, TaskPortName(task.def->getParamDecl(index)));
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
