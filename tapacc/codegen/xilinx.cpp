#include "backend.h"

#include <map>
#include <string>
#include <string_view>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/TypeLoc.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Lex/Lexer.h"
#include "edit_sink.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/Support/raw_ostream.h"

#include "conventions.h"
#include "emit.h"
#include "frontend/classify.h"
#include "frontend/diag.h"

namespace tapa::cc {

namespace {

void EmitDummyRead(const std::string& name, CodeSink& out,
                   bool is_const = false) {
  // Unary + reads the volatile byte before discarding it. A named
  // temporary could shadow the very parameter being read.
  out.Line("void(+reinterpret_cast<volatile ", is_const ? "const " : "",
           "uint8_t&>(", name, "));");
}

void AddPragmaToBody(EditSink& edits, const clang::Stmt* body,
                     const std::string& pragma) {
  if (const auto* compound = llvm::dyn_cast<clang::CompoundStmt>(body)) {
    edits.InsertTextAfterToken(compound->getLBracLoc(),
                               "\n#pragma " + pragma + "\n");
  } else {
    edits.InsertTextBefore(body->getBeginLoc(), "_Pragma(\"" + pragma + "\")");
  }
}

void AddPragmaAfterStmt(EditSink& edits, const clang::Stmt* stmt,
                        const std::string& pragma) {
  edits.InsertTextAfterToken(stmt->getEndLoc(), "\n#pragma " + pragma + "\n");
}

void EmitControl(const std::string& name, InterfaceLevel level, CodeSink& out) {
  if (level == InterfaceLevel::kTop) {
    out.Pragma({"HLS interface s_axilite port =", name, "bundle = control"});
  } else {
    out.Pragma({"HLS interface ap_none port =", name, "register"});
  }
}

void EmitFifo(const std::string& fifo, CodeSink& out,
              const char* packing = "bit") {
  out.Pragma({"HLS interface ap_fifo port =", fifo});
  out.Pragma({"HLS aggregate variable =", fifo, packing});
}

void TouchStream(const std::string& name, bool input, CodeSink& out) {
  out.Line("void(", FifoVar(name), input ? ".empty());" : ".full());");
  if (input) out.Line("void(", PeekVar(name), ".empty());");
}

// Emit all data FIFOs, then the two peek FIFOs, then the accesses that
// keep the ports live. Preserve the generated pragma spacing.
void EmitLowerAsyncMmap(const std::string& name, CodeSink& out) {
  // Memory transfers use the C++ layout of each element, including padding
  // between lanes and fields. Addresses and responses remain bit packed.
  const auto packing = [](const AsyncChannel& channel, const char* packed) {
    return channel.payload == AsyncPayload::kData ? "compact=none" : packed;
  };
  for (const auto& channel : kAsyncChannels)
    EmitFifo(FifoVar(name + "." + channel.name), out, packing(channel, " bit"));
  for (const auto& channel : kAsyncChannels) {
    if (!channel.IsInput()) continue;
    const auto tag = std::string(".") + channel.name;
    out.Pragma({"HLS disaggregate variable =", name, tag});
    EmitFifo(PeekVar(name + tag), out, packing(channel, "bit"));
  }
  for (const auto& channel : kAsyncChannels)
    TouchStream(name + "." + channel.name, channel.IsInput(), out);
}

void EmitStreamFifos(const Port& port, CodeSink& out) {
  out.Pragma({"HLS disaggregate variable =", port.name});
  if (IsAsyncMmap(port.kind)) return EmitLowerAsyncMmap(port.name, out);
  if (IsFramesPort(port.kind)) {
    // A frame has a latency-one bank for its data. The acquire and
    // release tokens are integer FIFOs with no extra pragmas.
    const auto& name = port.name;
    out.Pragma({"HLS interface ap_memory port =", name + "._buf",
                "storage_type = ram_1p latency = 1"});
    out.Pragma({"HLS aggregate variable =", name + "._buf", "bit"});
    out.Line("void(", name, "._acquire.empty());");
    out.Line("void(", name, "._release.full());");
    return;
  }
  const bool input = IsInputStream(port.kind);
  if (IsStreamArrayPort(port.kind))
    out.Pragma({"HLS array_partition variable =", port.name, "complete"});
  for (uint32_t lane = 0; lane < port.channels; ++lane) {
    const auto name = port.NameAt(lane);
    EmitFifo(FifoVar(name), out);
    if (input) EmitFifo(PeekVar(name), out);
    TouchStream(name, input, out);
  }
}

// The wrapper forwards the graph's parameters in order. Only an upper
// shell expands ports into addresses, and it makes no call.
std::string Wrapper(const TaskSignature& task,
                    const std::vector<std::string>& params,
                    const CodeSink& body, llvm::StringRef callee) {
  std::string code;
  llvm::raw_string_ostream out(code);
  out << "\n\n";
  if (!task.aie_entry.empty()) out << "TAPA_AIE_INLINE ";
  out << "void " << task.name << '(';
  llvm::interleaveComma(params, out);
  out << ") {\n";
  if (!body.Str().empty()) out << body.Str() << '\n';
  if (!callee.empty()) {
    out << "  " << callee << '(';
    llvm::interleaveComma(task.ports, out,
                          [&](const auto& port) { out << port.name; });
    out << ");\n";
  }
  out << "}\n";
  return code;
}

}  // namespace

void Backend::EmitPortPreamble(const PortContext& p, CodeSink& out) const {
  const auto& port = p.formal;
  if (target_ == SynthTarget::Aie) return;
  if (target_ == SynthTarget::Ignore) {
    // The black box keeps its portable signature, including memory ports.
    if (IsStreamInterface(port.kind))
      EmitDummyStreamRW(p, out, /*qdma=*/false);
    else
      EmitDummyRead(
          port.name, out,
          p.param->getType().getNonReferenceType().isConstQualified());
  } else if (level_ == InterfaceLevel::kTop && port.ring) {
    // Emit each base address now and its counters after the last port.
    for (const auto& control : p.controls) {
      EmitControl(control, level_, out);
      EmitDummyRead(control, out);
    }
  } else if (IsStreamInterface(port.kind)) {
    if (level_ == InterfaceLevel::kTop) {
      out.Pragma({"HLS interface axis port =", port.name});
    } else {
      EmitStreamFifos(port, out);
    }
    if (level_ != InterfaceLevel::kLower)
      EmitDummyStreamRW(p, out, level_ == InterfaceLevel::kTop);
  } else if (level_ != InterfaceLevel::kLower) {
    // Scalars and memory addresses share the shell's control interface.
    for (const auto& control : p.controls) EmitControl(control, level_, out);
    const bool is_const =
        !IsMmapArray(port.kind) && p.param->getType().isConstQualified();
    for (const auto& control : p.controls)
      EmitDummyRead(control, out, is_const);
  } else if (IsAsyncMmap(port.kind)) {
    EmitStreamFifos(port, out);
  } else if (IsMmapArray(port.kind)) {
    out.Line("#error ", TapaTypeName(port.kind),
             " not supported for lower level tasks");
  } else if (port.kind == TapaKind::kMmap) {
    out.Pragma({"HLS interface m_axi port =", port.name,
                "offset = direct bundle =", port.name});
  }
}

std::string Backend::GenerateWrapper(const TaskDecl& binding) const {
  const auto& task = binding.signature;
  // The concrete signature, call and interface pragmas follow the same
  // parameter order. An upper task's wrapper is just its interface shell.
  const bool upper = task.level == TaskLevel::kUpper;
  std::vector<std::string> params;
  CodeSink sink(/*indent=*/true);
  EmitShellPragmas(binding, sink);
  for (const auto& port : ports_) {
    EmitPortPreamble(port, sink);
    const auto& formal = port.formal;
    if (upper && IsMmapInterface(formal.kind)) {
      for (const auto& name : port.controls)
        params.push_back("uint64_t " + name);
    } else {
      const auto frame =
          task.IsAieKernel() ? formal.FrameAttribute() : std::nullopt;
      params.push_back(ParameterType(port, frame) + " " + formal.name);
    }
  }

  // A helper or parameter at the insertion site can shadow the task.
  return Wrapper(task, params, sink, upper ? "" : "::" + task.readable_name);
}

std::string GenerateMover(const TaskModel& mover, bool writes,
                          const PortDecl& site) {
  const auto payload = ElementTypeAtSite(site);
  CodeSink sink(/*indent=*/true);
  std::vector<std::string> params;
  for (const auto& port : mover.ports) {
    auto type = port.element;
    if (IsAsyncMmap(port.kind)) {
      type = payload;
    } else if (IsInputStream(port.kind) == writes) {
      // The data-carrying stream transports whole memory words. A short
      // write beat must even preserve header bits in the payload's padding.
      type = "tapa::internal::memory_beat<" + payload + ">";
      if (writes) type = "tapa::internal::write_beat<" + type + ">";
    }
    params.push_back(std::string("tapa::") + TapaTypeName(port.kind) + "<" +
                     type + ">& " + port.name);
    EmitStreamFifos(port, sink);
  }
  return Wrapper(
      mover, params, sink,
      writes ? "tapa::internal::serve_writes" : "tapa::internal::serve_reads");
}

void Backend::RewriteDeclSignature(const TaskDecl& task,
                                   const clang::FunctionDecl* decl,
                                   EditSink& edits) const {
  // Matching declarations share the control layout. Each edit still
  // uses that declaration's own source locations.
  const auto params = decl->parameters();
  std::vector<PortContext> local;
  if (!llvm::equal(params, ports_, [](const auto* param, const auto& p) {
        return param->getName() == p.formal.name;
      }))
    local = ProjectPorts(task, decl);
  bool rewrote_axis_stream = false;
  std::string counters;
  const auto named = [](const std::string& name) {
    return name.empty() ? std::string() : " " + name;
  };
  for (auto [param, port] : llvm::zip(params, local.empty() ? ports_ : local)) {
    const auto& formal = port.formal;
    const auto kind = formal.kind;
    if (kind == TapaKind::kMmap || IsAsyncMmap(kind)) {
      edits.ReplaceText(
          param->getTypeSourceInfo()->getTypeLoc().getSourceRange(),
          "uint64_t");
      if (!port.controls.front().empty())
        edits.ReplaceText(param->getLocation(), port.controls.front());
    } else if (formal.HasBaseAddress()) {
      // Keep each base address in place. All extra ring registers follow
      // the last parameter to preserve the host's argument indices.
      std::string text;
      for (const auto& control : port.controls) {
        if (!text.empty()) text += ", ";
        text += "uint64_t" + named(control);
      }
      for (const auto& ring : port.rings) {
        counters += ", uint32_t" + named(ring.host) + ", uint32_t&" +
                    named(ring.kernel) + ", uint64_t&" + named(ring.shape);
      }
      // Empty expansions and their attributes share a single edit.
      if (!text.empty()) edits.ReplaceText(param->getSourceRange(), text);
    } else if (level_ == InterfaceLevel::kTop && IsSingleStreamPort(kind)) {
      // Vitis top-level streams become axis interfaces. Rewrite the type to
      // hls::stream<qdma_axis<W>> so Vitis HLS emits `{name}_TDATA/_TVALID/
      // _TREADY/_TLAST` (what the cosim testbench binds to), instead of the
      // `tapa::istream` disaggregated `_s_*` member ports.
      edits.ReplaceText(
          param->getTypeSourceInfo()->getTypeLoc().getSourceRange(),
          "hls::stream<qdma_axis<" + std::to_string(formal.AxisDataWidth()) +
              ", 0, 0, 0> >&");
      rewrote_axis_stream = true;
    }
  }
  // A declaration can live in a header included before the definition.
  // Make qdma_axis available at each rewritten declaration, not just in
  // the translation unit containing the function body. The headers go at
  // file scope, ahead of any namespace or linkage block the declaration
  // sits in: included inside one, their own `hls` namespace would nest in
  // it and no longer name the vendor's.
  if (rewrote_axis_stream) {
    const clang::Decl* outer = decl;
    for (const clang::DeclContext* dc = decl->getLexicalDeclContext();
         dc != nullptr && !dc->isTranslationUnit();
         dc = dc->getLexicalParent()) {
      outer = llvm::cast<clang::Decl>(dc);
    }
    edits.InsertTextAfter(
        edits.getSourceMgr().getExpansionLoc(outer->getBeginLoc()),
        "#include \"ap_axi_sdata.h\"\n"
        "#include \"hls_stream.h\"\n\n");
  }
  if (!counters.empty()) {
    edits.InsertTextBefore(decl->getFunctionTypeLoc().getRParenLoc(), counters);
  }
}

namespace {

// Vitis links the kernel and all its declarations with C linkage.
void WrapExternC(const clang::FunctionDecl* decl, EditSink& edits) {
  edits.InsertTextAfter(decl->getBeginLoc(), "extern \"C\" {\n\n");
  constexpr char close[] = "\n\n}  // extern \"C\"\n";
  if (decl->isThisDeclarationADefinition()) {
    edits.InsertTextAfterToken(decl->getEndLoc(), close);
    return;
  }
  // A declaration ends before its semicolon. Do not consume the next token.
  const auto end = clang::Lexer::findLocationAfterToken(
      decl->getEndLoc(), clang::tok::semi, edits.getSourceMgr(),
      edits.getLangOpts(), /*SkipTrailingWhitespaceAndNewLine=*/false);
  edits.InsertTextBefore(end, close);
}

void EmitRingControls(const std::vector<PortContext>& ports, CodeSink& sink) {
  // The generated pragmas are ordered by name, the signature by position.
  std::multimap<std::string_view, const PortContext::Ring*> rings;
  for (const auto& port : ports)
    for (const auto& ring : port.rings) rings.emplace(ring.base, &ring);
  for (const auto& [base, ring] : rings) {
    EmitControl(ring->host, InterfaceLevel::kTop, sink);
    EmitDummyRead(ring->host, sink);
    for (const auto* output : {&ring->kernel, &ring->shape}) {
      EmitControl(*output, InterfaceLevel::kTop, sink);
      sink.Line(*output, " = 0;");
    }
    sink.Line("");
  }
}

}  // namespace

void Backend::RewriteSignature(const TaskDecl& task, EditSink& edits) const {
  if (target_ != SynthTarget::HLS || level_ == InterfaceLevel::kLower) return;

  // Middle/top: replace mmap parameters with 64-bit base addresses, on every
  // declaration of the function (the forward declaration and the definition),
  // so the emitted signatures agree. Walk backwards from the last one:
  // adjacent declarations share line-marker anchors, so the relative edit
  // order in a header must be independent of which declaration this TU owns.
  for (const auto* decl : task.def->getMostRecentDecl()->redecls()) {
    RewriteDeclSignature(task, decl, edits);
    if (level_ == InterfaceLevel::kTop &&
        !decl->isThisDeclarationADefinition()) {
      WrapExternC(decl, edits);
    }
  }
}

bool Backend::RewriteTaskFunc(const TaskDecl& task, EditSink& edits) const {
  const auto* func = task.def;
  const auto* body = func->getBody();
  if (!body || !func->isThisDeclarationADefinition()) return false;
  if (target_ == SynthTarget::Aie) {
    RewriteAieTask(task, edits);
    return true;
  }
  const bool keep =
      target_ == SynthTarget::HLS && level_ == InterfaceLevel::kLower;
  CodeSink sink;
  sink.Append(keep ? "\n" : "{\n");
  EmitShellPragmas(task, sink);
  for (const auto& port : ports_) {
    EmitPortPreamble(port, sink);
    sink.Line("");
  }
  if (keep) {
    edits.InsertTextAfterToken(body->getBeginLoc(), sink.Str());
  } else {
    // Upper tasks and black boxes keep only the interface.
    if (level_ == InterfaceLevel::kTop) {
      EmitRingControls(ports_, sink);
      sink.Append(
          "#pragma HLS interface s_axilite port = return bundle = control\n");
    }
    sink.Append("}\n");
    edits.ReplaceText(body->getSourceRange(), sink.Str());
    if (level_ == InterfaceLevel::kTop) WrapExternC(func, edits);
  }
  if (target_ == SynthTarget::HLS) RemoveInline(func, edits);
  return keep;
}

void Backend::RewritePlKernel(const TaskDecl& top, EditSink& edits) const {
  RewriteDeclSignature(top, top.def, edits);
  RewriteTaskFunc(top, edits);
}

bool Backend::RewriteHelperFunc(const clang::FunctionDecl* func,
                                EditSink& edits) const {
  if (target_ == SynthTarget::Aie) return true;
  if (target_ == SynthTarget::Ignore) {
    if (const auto* body = func->getBody())
      edits.ReplaceText(body->getSourceRange(), "{}\n");
    return false;
  }
  if (!func->isThisDeclarationADefinition()) return false;
  // The C++ inline keyword is the portable inlining control: `inline` means
  // always inline, no keyword means never inline. Emit the vendor pragma AND
  // the standard clang attribute as a consistent pair — the pragma is what
  // the tool consumes today, the attribute pins the decision in the front
  // end so a vendor silently dropping the pragma cannot flip hierarchy.
  // (always_inline legally requires the inline keyword; both branches
  // satisfy their precondition by construction.)
  // Policy spans the whole redeclaration chain (`inline` on any declaration
  // makes the function inline).
  clang::SourceLocation insert = func->getBeginLoc();
  if (const auto* tp = func->getDescribedFunctionTemplate()) {
    // The attribute must follow the template header, not precede it.
    insert = tp->getTemplateParameters()->getRAngleLoc().getLocWithOffset(1);
  } else if (func->getTemplateSpecializationInfo() != nullptr) {
    // An explicit specialization: attributes may not precede the
    // `template <>` introducer; insert at the decl-specifier start.
    insert = func->getInnerLocStart();
  }
  const bool is_inline = func->isInlined();
  if (is_inline && !func->isInlineSpecified()) {
    // always_inline requires the keyword on this declaration; the chain may
    // carry it on an earlier one.
    edits.InsertTextBefore(insert, "inline ");
  }
  edits.InsertTextBefore(insert, is_inline ? " __attribute__((always_inline)) "
                                           : " __attribute__((noinline)) ");
  // A body written in a macro cannot be rewritten (the pragma would land in
  // the expansion); the attribute pair still applies.
  const clang::SourceManager& sm = edits.getSourceMgr();
  const clang::Stmt* body = func->getBody();
  if (sm.isMacroBodyExpansion(body->getBeginLoc())) {
    llvm::errs() << "Warning: helper " << func->getNameAsString()
                 << " has a macro body; inline pragma not emitted\n";
    return true;
  }
  AddPragmaToBody(edits, body, is_inline ? "HLS inline" : "HLS inline off");
  return true;
}

namespace {

// Optional text uses an empty string. Clang marks omitted integer fields
// with UINT32_MAX because zero is a valid dimension, latency or offset.
std::string Option(const char* field, llvm::StringRef value) {
  return value.empty() ? "" : std::string(" ") + field + " = " + value.str();
}

std::string Option(const char* field, uint32_t value) {
  if (value == UINT32_MAX) return {};
  return Option(field, std::to_string(static_cast<int>(value)));
}

std::string FormatPipeline(const clang::TapaPipelineAttr& attr) {
  const int ii = attr.getII();
  if (ii == 0) return "HLS pipeline off";
  std::string pragma = "HLS pipeline" + Option("style", attr.getStyle());
  if (ii > 0) pragma += " II = " + std::to_string(ii);
  return pragma;
}

std::string FormatDependence(const clang::TapaDependenceAttr& attr,
                             EditSink& edits) {
  std::string pragma = "HLS dependence variable = " + attr.getVariable().str() +
                       Option("class", attr.getClassName()) +
                       Option("type", attr.getType()) +
                       Option("direction", attr.getDirection());
  if (!attr.getDependent()) return pragma + " dependent = false";
  pragma += " dependent = true";
  // Keep the spelled macro or constant, or the contents of a string.
  if (const auto* expr = attr.getDistance()) {
    const auto* literal =
        llvm::dyn_cast<clang::StringLiteral>(expr->IgnoreImpCasts());
    if (literal && !literal->isUnevaluated() &&
        literal->getCharByteWidth() != 1) {
      ErrorAt(edits.getASTContext(), literal->getBeginLoc(),
              "dependence distance requires a narrow string literal "
              "or an integer constant");
      return {};
    }
    const auto distance =
        literal
            ? literal->getString()
            : clang::Lexer::getSourceText(
                  clang::CharSourceRange::getTokenRange(expr->getSourceRange()),
                  edits.getSourceMgr(), edits.getLangOpts());
    pragma += " distance = " + distance.str();
  }
  return pragma;
}

std::string FormatRegionPragma(const clang::Attr& attr, EditSink& edits) {
  if (const auto* pipeline = llvm::dyn_cast<clang::TapaPipelineAttr>(&attr))
    return FormatPipeline(*pipeline);
  if (const auto* unroll = llvm::dyn_cast<clang::TapaUnrollAttr>(&attr)) {
    const int factor = unroll->getFactor();
    return factor ? "HLS unroll factor = " + std::to_string(factor)
                  : "HLS unroll";
  }
  // Both bounds are required, including a combinational latency of zero.
  const auto bounds = [](int min, int max) {
    return " min = " + std::to_string(min) + " max = " + std::to_string(max);
  };
  if (const auto* trip = llvm::dyn_cast<clang::TapaTripcountAttr>(&attr))
    return "HLS loop_tripcount" + bounds(trip->getMin(), trip->getMax());
  if (const auto* latency = llvm::dyn_cast<clang::TapaLatencyAttr>(&attr))
    return "HLS latency" + bounds(latency->getMin(), latency->getMax());
  if (const auto* flatten = llvm::dyn_cast<clang::TapaFlattenAttr>(&attr))
    return flatten->getEnable() ? "HLS loop_flatten" : "HLS loop_flatten off";
  if (const auto* dependence = llvm::dyn_cast<clang::TapaDependenceAttr>(&attr))
    return FormatDependence(*dependence, edits);
  if (llvm::isa<clang::TapaBalanceAttr>(attr)) return "HLS expression_balance";
  return {};
}

// Declarations and function parameters share the same field order.
std::string FormatDeclPragma(const clang::Attr& attr, const std::string& name) {
  const auto variable = " variable = " + name;
  if (const auto* part = llvm::dyn_cast<clang::TapaPartitionAttr>(&attr))
    return "HLS array_partition" + variable + " type = " +
           clang::TapaPartitionAttr::ConvertPartTypeToStr(part->getType()) +
           Option("factor", part->getFactor()) + Option("dim", part->getDim());
  if (const auto* storage = llvm::dyn_cast<clang::TapaStorageAttr>(&attr))
    return "HLS bind_storage" + variable + Option("type", storage->getType()) +
           Option("impl", storage->getImpl()) +
           Option("latency", storage->getLatency());
  if (llvm::isa<clang::TapaAggregateAttr>(attr))
    return "HLS aggregate" + variable;
  if (const auto* map = llvm::dyn_cast<clang::TapaArrayMapAttr>(&attr)) {
    const auto orient = map->getOrient();
    return "HLS array_map" + variable +
           " instance = " + map->getInstance().str() +
           Option("offset", map->getOffset()) +
           (orient.empty() ? "" : " " + orient.str());
  }
  if (const auto* op = llvm::dyn_cast<clang::TapaBindOpAttr>(&attr))
    return "HLS bind_op" + variable + " op = " + op->getOp().str() +
           " impl = " + op->getImpl().str() +
           Option("latency", op->getLatency());
  return {};
}

}  // namespace

void Backend::EmitShellPragmas(const TaskDecl& task, CodeSink& out) const {
  if (target_ != SynthTarget::HLS || level_ == InterfaceLevel::kLower) return;
  for (const auto& port : ports_) {
    for (const auto* attr : port.param->attrs()) {
      for (const auto& control : port.controls) {
        const auto pragma = FormatDeclPragma(*attr, control);
        if (!pragma.empty()) out.Pragma({pragma});
      }
    }
  }
  for (const auto* attr : task.def->specific_attrs<clang::TapaPipelineAttr>())
    out.Pragma({FormatPipeline(*attr)});
  if (out.HasLines()) out.Line("");
}

void Backend::LowerRegionAttr(const clang::Attr& attr, const clang::Stmt& body,
                              PragmaRegion region, EditSink& edits) const {
  if (target_ == SynthTarget::Aie)
    return LowerAieRegion(attr, body, region, edits);
  const std::string pragma = FormatRegionPragma(attr, edits);
  if (!pragma.empty()) AddPragmaToBody(edits, &body, pragma);
}

// A shared declaration can introduce several independent FIFOs.
void Backend::LowerDecl(const clang::DeclStmt& decl, EditSink& edits) const {
  if (target_ != SynthTarget::HLS) return;
  for (const auto* d : decl.decls()) {
    const auto* var = llvm::dyn_cast<clang::VarDecl>(d);
    if (!var || ClassifyTapaType(var->getType()) != TapaKind::kStream) continue;
    const auto depth = StreamDepth(var, TapaKind::kStream);
    AddPragmaAfterStmt(edits, &decl,
                       "HLS stream variable = " + var->getNameAsString() +
                           "._ depth = " + std::to_string(depth));
  }
}

void Backend::LowerVarAttr(const clang::Attr& attr, const clang::VarDecl& var,
                           const clang::Stmt& site, EditSink& edits) const {
  if (target_ == SynthTarget::Aie) return LowerAieVar(attr, edits);
  auto pragma = FormatDeclPragma(attr, var.getNameAsString());
  if (llvm::isa<clang::DeclStmt>(site)) {
    // Region attributes before a declaration attach to its variables.
    if (pragma.empty()) pragma = FormatRegionPragma(attr, edits);
    if (!pragma.empty()) AddPragmaAfterStmt(edits, &site, pragma);
  } else if (!pragma.empty()) {
    AddPragmaToBody(edits, &site, pragma);
  }
}

}  // namespace tapa::cc
