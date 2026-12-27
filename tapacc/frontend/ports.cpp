#include "ports.h"

#include <cstdint>
#include <map>
#include <string>

#include "clang/Basic/Diagnostic.h"
#include "llvm/ADT/STLExtras.h"

#include "classify.h"
#include "diag.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

// Stream channels and async_mmap have connection identity. Other memory
// interfaces are pointer-like handles, passed by value like scalars.
void CheckParamShape(const clang::ParmVarDecl* param, TapaKind kind) {
  const auto type = param->getType();
  const bool by_ref = IsStreamInterface(kind) || IsAsyncMmap(kind);
  if (IsStreamInstance(kind)) {
    // A channel has no direction. Treating it as a scalar would bind it to
    // the s_axilite control bundle and fail only much later in Vitis HLS.
    DeclError(param,
              "tapa::%0 parameter '%1' declares a channel rather than a "
              "port; a task reads a channel through tapa::i%0 and writes "
              "one through tapa::o%0. tapa::%0 belongs in the body of an "
              "upper task, where it connects two invocations")
        << TapaTypeName(kind) << param->getNameAsString();
  } else if (type.getNonReferenceType()->isPointerType()) {
    DeclError(param,
              "raw pointer task parameter '%0' is not a TAPA memory "
              "port; use tapa::mmap<T> by value for off-chip memory")
        << param->getNameAsString();
  } else if (by_ref ? !type->isLValueReferenceType()
                    : type->isReferenceType()) {
    const auto category = by_ref || IsMmapInterface(kind)
                              ? std::string("tapa::") + TapaTypeName(kind)
                              : "scalar task";
    DeclError(param, "%0 parameter '%1' must be passed by %2")
        << category << param->getNameAsString()
        << (by_ref ? "reference" : "value (not by reference)");
  }
}

}  // namespace

uint64_t PortWidth(const clang::ParmVarDecl* param, TapaKind kind) {
  if (param->getType()->isDependentType()) return 0;
  if (IsStreamInterface(kind)) return StreamElementWidth(param);
  const auto& ctx = param->getASTContext();
  if (IsMmapInterface(kind))
    return BitWidth(ctx, TemplateArgType(ElementArgument(param)));
  return ScalarType(ctx, param->getType()).Width();
}

std::vector<Port> IndexPorts(const clang::FunctionDecl* def) {
  std::vector<Port> parameters;
  parameters.reserve(def->getNumParams());
  const auto* pattern = def->isFunctionTemplateSpecialization()
                            ? def->getTemplateInstantiationPattern()
                            : nullptr;
  for (const auto* param : def->parameters()) {
    auto& formal = parameters.emplace_back();
    formal.name = param->getNameAsString();
    formal.kind = ClassifyTapaType(param);
    if (formal.IsArray()) formal.channels = ArraySize(param);
    formal.width = PortWidth(param, formal.kind);
    if (pattern) formal.primary_index = param->getFunctionScopeIndex();
  }
  if (!pattern || llvm::none_of(pattern->parameters(), [](const auto* p) {
        return p->isParameterPack();
      }))
    return parameters;

  // Substitution preserves the source location even when a redeclaration
  // renames a pack. Every expanded element inherits the same annotations.
  std::map<clang::SourceLocation, unsigned> positions;
  for (const auto* decl : pattern->redecls())
    for (const auto* param : decl->parameters())
      positions.emplace(param->getLocation(), param->getFunctionScopeIndex());
  std::map<std::string, unsigned> spellings;
  for (auto [port, param] : llvm::zip(parameters, def->parameters())) {
    port.primary_index = positions.at(param->getLocation());
    ++spellings[port.name];
  }
  // Reserve every original name before distinguishing repeated spellings.
  for (unsigned i = 0; i < parameters.size(); ++i) {
    auto& name = parameters[i].name;
    if (name.empty() || spellings.at(name) == 1) continue;
    name += "_" + std::to_string(i);
    while (spellings.count(name)) name = "tapa_" + name;
  }
  return parameters;
}

void CompletePorts(const clang::FunctionDecl* def, TaskModel& task) {
  const auto& ctx = def->getASTContext();
  for (const auto* param : def->parameters()) {
    auto& port = task.ports.at(param->getFunctionScopeIndex());
    const auto kind = port.kind;
    const auto& name = port.name;
    CheckParamShape(param, kind);
    if (name.empty()) {
      // A port is known by its parameter's name, in the graph and in the
      // vendor's RTL alike.
      DeclError(param,
                "parameter %0 of task '%1' has no name; every task "
                "parameter is a port, which its name identifies")
          << param->getFunctionScopeIndex() + 1 << def->getNameAsString();
    }
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) break;
    const bool stream = IsStreamInterface(kind);
    const bool memory = IsMmapInterface(kind);
    const bool scalar = !stream && !memory;
    const auto* arg = scalar ? nullptr : ElementArgument(param);
    const auto type = TemplateArgType(arg);
    // The AI Engine chooses its runtime parameter type from the graph.
    // An alias can hide a double or spell one inside an integer name.
    auto scalar_type = param->getType();
    if (scalar && task.IsAieKernel() && scalar_type->isArithmeticType())
      scalar_type = scalar_type.getCanonicalType().getUnqualifiedType();
    port.element = scalar ? scalar_type.getAsString(ctx.getPrintingPolicy())
                          : TemplateArgName(arg);
    const auto bits = port.width;
    if (!bits || bits > UINT32_MAX) {
      // A stream of arbitrary-precision numbers can carry its declared
      // width even if only a declaration of its element is visible.
      if (!bits && !type.isNull() && type->isIncompleteType()) {
        DeclError(param,
                  "element type '%0' of %3 parameter '%1' is "
                  "incomplete where task '%2' is defined; the port's "
                  "width is the element's, so define the type there")
            << port.element << name << def->getNameAsString()
            << (stream ? "stream" : "memory");
      } else {
        DeclError(param,
                  "type '%0' of port '%1' of task '%2' has a width "
                  "outside the task graph's range of 1 to 2^32 - 1 bits")
            << port.element << name << def->getNameAsString();
      }
      port.width = 0;
      continue;
    }
    if (kind == TapaKind::kHmap) {
      const auto count = GraphSizeArg(param, 1, "chan_count");
      port.channels = count.value_or(0);
      port.chan_size = GraphSizeArg(param, 2, "chan_size");
      if (count == 0 || port.chan_size == 0)
        DeclError(param, "hmap '%0' requires positive chan_count and chan_size")
            << name;
    } else if (port.IsArray()) {
      port.channels = ArraySize(param, "channel count");
    } else if (IsFramesPort(kind)) {
      if (task.level != TaskLevel::kLower) {
        DeclError(param,
                  "tapa::%0 parameter '%1' of upper task '%2': a frame port "
                  "belongs to a leaf task, and its stream to the task "
                  "that invokes it")
            << TapaTypeName(kind) << name << task.name;
      }
      port.frame = GraphSizeArg(param, 1, "frame size");
    }
  }
}

}  // namespace tapa::cc
