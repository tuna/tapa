#include "ports.h"

#include <cstdint>
#include <map>
#include <string>
#include <utility>

#include "clang/Basic/Diagnostic.h"

#include "classify.h"
#include "codegen/conventions.h"
#include "diag.h"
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

std::vector<TaskParameter> TaskParameters(const clang::FunctionDecl* def) {
  std::vector<TaskParameter> parameters;
  parameters.reserve(def->getNumParams());
  std::map<std::string, unsigned> spellings;
  for (const auto* param : def->parameters()) {
    auto& formal = parameters.emplace_back();
    formal.name = param->getNameAsString();
    formal.kind = ClassifyTapaType(param);
    if (formal.IsArray()) formal.channels = ArraySize(param);
    if (IsStreamInterface(formal.kind) && !param->getType()->isDependentType())
      formal.stream_width = StreamElementWidth(param);
    if (def->isFunctionTemplateSpecialization()) ++spellings[formal.name];
  }
  // Clang repeats the pack's spelling for each element. Distinguish
  // expansions by position and reserve every original name first.
  if (!spellings.empty()) {
    for (unsigned i = 0; i < parameters.size(); ++i) {
      auto& name = parameters[i].name;
      if (name.empty() || spellings.at(name) == 1) continue;
      name += "_" + std::to_string(i);
      while (spellings.count(name)) name = "tapa_" + name;
    }
  }
  return parameters;
}

std::vector<Port> BuildPorts(const clang::ASTContext& ctx,
                             const TaskModel& task) {
  std::vector<Port> ports;
  for (const auto* param : task.def->parameters()) {
    const auto& formal = task.Parameter(param);
    const auto kind = formal.kind;
    const auto& name = formal.name;
    CheckParamShape(ctx, param, kind);
    if (name.empty()) {
      // A port is known by its parameter's name, in the graph and in the
      // vendor's RTL alike.
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       param->getLocation(),
                       "parameter %0 of task '%1' has no name; every task "
                       "parameter is a port, which its name identifies")
          << std::to_string(param->getFunctionScopeIndex() + 1)
          << task.def->getNameAsString();
    }
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) break;
    const bool stream = IsStreamInterface(kind);
    const bool memory = IsMmapInterface(kind);
    const bool scalar = !stream && !memory;
    const std::string elem =
        scalar ? param->getType().getAsString(ctx.getPrintingPolicy())
               : ElementTypeName(param);
    const uint64_t bits = scalar   ? ScalarType(ctx, param->getType()).Width()
                          : stream ? formal.stream_width
                                   : ElementWidth(param);
    if (!bits || bits > UINT32_MAX) {
      // A stream of arbitrary-precision numbers can carry its declared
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
            << elem << name << task.def->getNameAsString()
            << (stream ? "stream" : "memory");
      } else {
        ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                         param->getLocation(),
                         "type '%0' of port '%1' of task '%2' has a width "
                         "outside the task graph's range of 1 to 2^32 - 1 bits")
            << elem << name << task.def->getNameAsString();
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
    port.ring = formal.ring;
    port.frame = formal.frame;
    if (IsStreamArrayPort(kind)) {
      port.chan_count = GraphSizeArg(param, 1, "channel count");
    } else if (IsFramesPort(kind)) {
      if (task.level != TaskLevel::kLower) {
        ReportCustomDiag(
            ctx, clang::DiagnosticsEngine::Error, param->getLocation(),
            "tapa::%0 parameter '%1' of upper task '%2': a frame port "
            "belongs to a leaf task, and its stream to the task "
            "that invokes it")
            << TapaTypeName(kind) << name << task.name;
      }
      port.frame = GraphSizeArg(param, 1, "frame size");
    } else if (kind == TapaKind::kHmap) {
      port.chan_count = GraphSizeArg(param, 1, "chan_count");
      port.chan_size = GraphSizeArg(param, 2, "chan_size");
    }
    ports.push_back(std::move(port));
  }
  return ports;
}

}  // namespace tapa::cc
