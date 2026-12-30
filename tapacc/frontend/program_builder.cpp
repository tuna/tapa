#include "program_builder.h"

#include <algorithm>
#include <set>
#include <tuple>
#include <variant>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/QualTypeNames.h"
#include "clang/Basic/SourceManager.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SmallPtrSet.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringExtras.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/ADT/Twine.h"
#include "llvm/Support/ErrorHandling.h"
#include "llvm/Support/raw_ostream.h"
#include "nlohmann/json.hpp"

#include "build_program.h"
#include "classify.h"
#include "codegen/conventions.h"
#include "codegen/edit_sink.h"
#include "codegen/tree_writer.h"
#include "diag.h"
#include "discover.h"
#include "invoke_parser.h"
#include "ports.h"
#include "type_args.h"
#include "vendor_scan.h"

namespace tapa::cc {

namespace {

// "file:line:col" as the user wrote it. Locations outlive their TU only in
// this rendered form, so every merge diagnostic carries these strings.
std::string PresumedLocString(const clang::ASTContext& ctx,
                              clang::SourceLocation loc) {
  const clang::PresumedLoc presumed =
      ctx.getSourceManager().getPresumedLoc(loc);
  if (!presumed.isValid()) return "<unknown location>";
  return (llvm::Twine(presumed.getFilename()) + ":" +
          llvm::Twine(presumed.getLine()) + ":" +
          llvm::Twine(presumed.getColumn()))
      .str();
}

llvm::StringRef MainFile(const clang::ASTContext& ctx) {
  const auto& sm = ctx.getSourceManager();
  return sm.getFilename(sm.getLocForStartOfFile(sm.getMainFileID()));
}

const char* LevelStr(TaskLevel level) {
  return level == TaskLevel::kUpper ? "upper" : "lower";
}

// Wire string for the root-level vendor flow.
const char* FlowStr(FlowTarget flow) {
  switch (flow) {
    case FlowTarget::kXilinxHls:
      return "xilinx-hls";
    case FlowTarget::kXilinxVitis:
      return "xilinx-vitis";
    case FlowTarget::kXilinxSlash:
      return "xilinx-slash";
  }
  llvm_unreachable("unknown vendor flow");
}

// The task serving one direction of an AI Engine task's async_mmap port.
// HLS folds a run of underscores in a top's name into one, so a mover's
// name never has two in a row.
std::string MoverName(const std::string& task, const std::string& port,
                      bool writes) {
  const std::string raw =
      "tapa_mover_" + task + "_" + port + (writes ? "_writes" : "_reads");
  std::string name;
  for (const char c : raw) {
    if (c == '_' && !name.empty() && name.back() == '_') continue;
    name += c;
  }
  return name;
}

}  // namespace

ProgramBuilder::Function::Function(const clang::FunctionDecl* decl)
    : plain_name(decl->getNameAsString()),
      fqn(decl->getQualifiedNameAsString()),
      internal(!IsExternalFreeFunction(decl)) {}

void ProgramBuilder::IndexDefinition(TuIndex& tu,
                                     const TuIndex::Binding& source) {
  const auto* def = source.decl;
  auto& owner = source.task;
  const bool first = !owner.tu;
  auto loc = PresumedLocString(tu.ctx, def->getLocation());
  // Compare the physical expansion site, independent of #line or the
  // presumed path printed in diagnostics. File IDs are local to one TU.
  const auto& sm = tu.ctx.getSourceManager();
  const auto at = sm.getExpansionLoc(def->getLocation());
  const auto [file, offset] = sm.getDecomposedLoc(at);
  const auto*& path = tu.paths[file];
  if (!path)
    path = &*spellings_.insert(CanonicalPath(sm.getFilename(at))).first;
  const auto site = std::pair{path, offset};
  const auto level = source.chain ? TaskLevel::kUpper : TaskLevel::kLower;
  std::string name, signature;
  llvm::raw_string_ostream readable(name);
  def->getNameForDiagnostic(readable, tu.ctx.getPrintingPolicy(),
                            /*Qualified=*/true);
  // A primary leaf needs unexpanded ports only if its body is selected.
  if (first && !owner.internal &&
      (source.chain || !def->getDescribedFunctionTemplate()))
    owner.ports = IndexPorts(def);
  const bool specialization = def->isFunctionTemplateSpecialization();
  bool implicit = false;
  if (specialization) {
    implicit = def->getTemplateSpecializationKind() ==
               clang::TSK_ImplicitInstantiation;
    signature = CanonicalSignature(def);
    // A wrapper can precede the definition. Retain aliases common to the
    // declaration and definition, since only one might be visible in
    // another copy of the shared header.
    const auto* prototype =
        def->getCanonicalDecl()->getType()->castAs<clang::FunctionProtoType>();
    for (auto [port, param, declared] :
         llvm::zip(owner.ports, def->parameters(), prototype->param_types())) {
      if (port.prototype || param->getType() == declared ||
          param->getType().getAsString() == declared.getAsString())
        continue;
      auto policy = tu.ctx.getPrintingPolicy();
      policy.SuppressTagKeyword = true;
      const auto common = tu.ctx.getCommonSugaredType(
          declared, param->getType(), /*Unqualified=*/true);
      const auto type = clang::TypeName::getFullyQualifiedType(
          common, tu.ctx, /*WithGlobalNsPrefix=*/true);
      port.prototype = &prototypes_.emplace_back(
          Port::Prototype{type.getAsString(policy),
                          type.getNonReferenceType().getAsString(policy),
                          TemplateArgName(ElementArgument(type))});
    }
  }
  if (owner.invalid_chain.empty() && source.invalid_chain.isValid()) {
    owner.invalid_chain = PresumedLocString(tu.ctx, source.invalid_chain);
    owner.hidden = source.hidden;
  }
  if (!first) {
    if (owner.tu != &tu.unit) owner.shared = true;
    const bool changed_signature =
        owner.readable_name != name || owner.signature != signature;
    const bool changed_level = owner.level != level;
    const bool changed_site = !implicit && owner.site != site;
    std::optional<Callees> callees;
    if (source.changed_graph && !changed_signature && !changed_level) {
      auto& names = callees.emplace();
      names.reserve(source.calls.size());
      for (const auto& call : source.DirectCalls())
        names.push_back(tu.Lookup(call.callee)->task.plain_name);
    }
    if (changed_signature || changed_level || changed_site || callees)
      differences_.emplace(
          owner, Difference{std::move(name), loc + " (" + tu.unit.file + ")",
                            changed_signature, changed_level, changed_site,
                            std::move(callees)});
    return;
  }

  owner.tu = &tu.unit;
  owner.loc = std::move(loc);
  owner.site = site;
  owner.level = level;
  owner.readable_name = std::move(name);
  owner.signature = std::move(signature);
  owner.pattern = def->isDependentContext();
  owner.is_template_spec = specialization;
  owner.name = specialization ? owner.key.substr(0, source.name_length)
                              : owner.plain_name;
  if (source.chain || owner.is_template_spec) {
    const auto* scope =
        source.chain ? def->getLexicalDeclContext() : def->getDeclContext();
    if (const auto* ns =
            llvm::dyn_cast<clang::NamespaceDecl>(scope->getRedeclContext()))
      owner.entry_scope = ns->getQualifiedNameAsString() + "::";
  }
  if (specialization)
    if (const auto* pattern = def->getTemplateInstantiationPattern())
      owner.primary = &tu.Lookup(pattern)->task;
}

void ProgramBuilder::TuIndex::CheckAnnotations(const clang::FunctionDecl* func,
                                               Function& task) {
  const auto record = [&](auto& table, const auto& key, const auto* attr,
                          auto value, const char* name) {
    const auto it = table.find(key);
    if (it != table.end() && it->second.value == value) {
      it->second.replayed = !index_;
    } else if (!index_) {
      ErrorAt(ctx, attr->getLocation(),
              "[[tapa::%0]] of '%1' changed between compiler passes")
          << name << func->getQualifiedNameAsString();
    } else if (it == table.end()) {
      table.emplace(
          key, Annotation<decltype(value)>{
                   value, false, PresumedLocString(ctx, attr->getLocation())});
    } else {
      ErrorAt(ctx, attr->getLocation(),
              "[[tapa::%0]] of '%1' differs from the one at %2; "
              "give every declaration of a task the same %0")
          << name << func->getQualifiedNameAsString() << it->second.loc;
    }
  };
  for (const auto* decl : func->redecls()) {
    for (const auto* attr : decl->specific_attrs<clang::TapaTargetAttr>())
      record(builder_.targets_, &task, attr, attr->getTarget(), "target");
    for (const auto* param : decl->parameters()) {
      if (!param->hasAttrs()) continue;
      const ParameterKey port{task, param->getFunctionScopeIndex()};
      for (const auto* attr : param->specific_attrs<clang::TapaFrameAttr>())
        record(builder_.frame_sizes_, port, attr, attr->getSize(), "frame");
      for (const auto* attr : param->specific_attrs<clang::TapaRingAttr>())
        record(builder_.ring_slots_, port, attr, attr->getSlots(), "ring");
    }
  }
}

// Start with every written declaration. Follow selected calls as well:
// implicit specializations have no spelling, and a definition outside
// the mirror must reach the rewriter for its non-mirrored file diagnostic.
ProgramBuilder::TuIndex::TuIndex(ProgramBuilder& builder,
                                 clang::ASTContext& ctx,
                                 const std::set<clang::FileID>& files,
                                 SourcePass pass, bool single)
    : ctx(ctx),
      unit(builder.UnitFor(ctx, pass != SourcePass::kRewrite)),
      builder_(builder),
      index_(pass != SourcePass::kRewrite) {
  // A single-command index may supply stream-close analysis after merge.
  file_funcs = CollectSourceFunctions(
      ctx, files, single || builder.stream_closes_ ? &instantiated : nullptr,
      pass == SourcePass::kVendorIndex ? ScanVendorCall : nullptr);
  llvm::SmallPtrSet<const Function*, 8> detached;
  const auto written = file_funcs.size();
  for (size_t i = 0; i < file_funcs.size(); ++i) {
    const auto* func = file_funcs[i];
    auto* source =
        Lookup(func, index_ && !func->isThisDeclarationADefinition());
    if (!source) continue;
    auto& owner = source->task;
    if (!source->decl) CheckAnnotations(func, owner);
    if (!source->Bind(func)) continue;
    // A target override can re-enable a source-ignored upper. Keep every
    // callee visible even when this definition adds no edges.
    for (const auto& [invoke, callee, scope] : source->DirectCalls()) {
      if (callee->isThisDeclarationADefinition() ||
          callee->isFunctionTemplateSpecialization())
        file_funcs.push_back(callee);
    }
    // Bind every definition once. Replay only the owning upper, with
    // the same cursor and argument checks as a duplicate definition.
    if (!index_ && (!owner.body || owner.tu != &unit)) continue;
    auto& edges = owner.invokes;
    if (!owner.tu) edges.reserve(source->calls.size());
    InvokeArguments::Positions positions;
    size_t ordinal = 0;
    for (const auto& site : source->calls) {
      if (!positions.Visit(site)) continue;
      const auto& [invoke, callee, scope] = site;
      auto* target = Lookup(callee);
      auto* child = target ? &target->task : nullptr;
      InvokeArguments args(invoke, func, callee, positions,
                           builder_.spellings_);
      if (single && args.step < 0 && args.Count()) detached.insert(child);
      if (!owner.tu) {
        edges.push_back(
            {*child, PresumedLocString(ctx, invoke->getArg(0)->getBeginLoc()),
             invoke->getNumArgs(), std::move(args)});
      } else if (ordinal >= edges.size() ||
                 (!index_ && edges[ordinal].arity != invoke->getNumArgs()) ||
                 !edges[ordinal].Merge(child, args)) {
        source->changed_graph = true;
        break;
      }
      ++ordinal;
    }
    source->changed_graph |= ordinal != edges.size();
    if (index_) builder_.IndexDefinition(*this, *source);
  }
  file_funcs.resize(written);

  // Only detached leaves can warn in a single command. With more than
  // one command, shared definitions must also agree on local exits.
  if (!index_ || (single && detached.empty())) return;
  ReturnCache returns;
  for (const auto& [key, source] : visible) {
    auto* task = &source.task;
    if (task->level == TaskLevel::kLower && !task->internal && !task->pattern &&
        (!single || detached.contains(task))) {
      const auto exit = FindExit(source.decl, returns);
      task->returns |= exit == ExitPath::kPossible;
      task->no_exit |= exit == ExitPath::kAbsent;
    }
  }
}

ProgramBuilder::TranslationUnit& ProgramBuilder::UnitFor(
    const clang::ASTContext& ctx, bool index) {
  const auto file = MainFile(ctx);
  for (auto& unit : units_)
    if (unit.file == file) return unit;
  if (index) return units_.emplace_back(TranslationUnit{file.str(), {}});
  llvm::report_fatal_error(
      "ProgramBuilder: rewriting an unindexed translation unit");
}

// The scanned-TU list every "found nothing anywhere" diagnostic carries.
std::string ProgramBuilder::ScannedTus() const {
  std::string scanned;
  for (const auto& unit : units_) {
    if (!scanned.empty()) scanned += ", ";
    scanned += unit.file;
  }
  return scanned;
}

bool ProgramBuilder::Fail(std::string message) {
  errors_.push_back(std::move(message));
  return false;
}

bool ProgramBuilder::PropagateAie(Function& top) {
  // A task with an explicit target keeps it and passes it down. The top
  // can set a default even if it needs the PL control interface itself.
  // Visit the nearest explicit defaults first for a stable conflict site.
  llvm::SmallVector<const Function*, 8> work;
  for (const Function& task : tasks_)
    if (task.issues_calls && task.target == SynthTarget::Aie)
      work.push_back(&task);
  for (size_t i = 0; i < work.size(); ++i) {
    const auto& parent = *work[i];
    for (const auto& edge : parent.Calls()) {
      auto& child = edge.callee;
      if (child.target_owner) continue;
      child.target = parent.target;
      child.target_owner = &parent;
      if (child.issues_calls) work.push_back(&child);
    }
  }
  // One task runs on one fabric. Check inherited defaults against every
  // other caller in stable declaration order.
  bool pl_below = false;
  for (const Function& task : tasks_) {
    for (const auto& edge : task.Calls()) {
      const auto& child = edge.callee;
      if (child.target != SynthTarget::Aie) pl_below = true;
      if (child.IsAieKernel() && !stream_closes_)
        stream_closes_ = std::make_unique<StreamCloses>();
      if (task.target == SynthTarget::Aie || !child.target_owner ||
          child.target_owner == &child)
        continue;
      return Fail("task '" + child.name + "' inherits the AI Engine from '" +
                  child.target_owner->name +
                  "' but is also invoked by the PL task '" + task.plain_name +
                  "' at " + edge.loc +
                  "; give it a target with [[tapa::target]] " +
                  "or --target so it runs on one fabric");
    }
  }
  // An AI Engine top needs no PL kernel when no task below it runs on the
  // PL and it takes no memory, which only PL movers serve: it stays on the
  // AI Engine, its stream arguments GMIOs and its scalars runtime
  // parameters.
  if (pl_below || llvm::any_of(top.ports, [](const auto& p) {
        return IsMmapInterface(p.kind);
      }))
    top.target = SynthTarget::HLS;
  return true;
}

bool ProgramBuilder::ResolveHierarchy(Function& top) {
  // A specialization may inherit annotations from a primary declaration
  // in another TU. Only written annotations participate in source replay.
  const auto apply = [&](const auto& attrs, auto bind) {
    if (attrs.empty()) return true;
    for (Function& task : tasks_) {
      for (unsigned i = 0; i < task.ports.size(); ++i) {
        auto& port = task.ports[i];
        auto attr = attrs.find({task, i});
        if (attr == attrs.end() && task.primary)
          attr = attrs.find({*task.primary, port.primary_index});
        if (attr != attrs.end() && !bind(task, port, attr->second))
          return false;
      }
    }
    return true;
  };
  const auto set_frame = [&](Function& model, Port& param, const auto& frame) {
    if (model.level != TaskLevel::kLower || !IsSingleStreamPort(param.kind) ||
        frame.value <= 0)
      return Fail(frame.loc +
                  ": [[tapa::frame(N)]] needs a positive N on a "
                  "tapa::istream or tapa::ostream parameter of a leaf task ('" +
                  param.name + "' of task '" + model.name + "')");
    param.frame = frame.value;
    return true;
  };
  if (!apply(frame_sizes_, set_frame)) return false;

  // A leaf declares frames. An upper can only forward them. Record
  // those ports once their children have completed, in postorder.
  llvm::SmallPtrSet<const Port*, 8> forwarded;
  const auto framed = [&](const Port& port) {
    return port.frame || IsFramesPort(port.kind) || forwarded.contains(&port);
  };
  struct Cursor {
    Function& task;
    size_t next = 0;
  };
  llvm::SmallVector<Cursor, 8> stack;
  llvm::SmallPtrSet<const Function*, 8> path;
  const auto enter = [&](Function& task) {
    if (task.level == TaskLevel::kLower || task.body) return true;
    if (!path.insert(&task).second)
      return Fail("task invocation cycle reaches '" + std::string(task.key) +
                  "'");
    stack.push_back({task});
    return true;
  };
  const auto visit = [&](Function& start, bool active) {
    if (!enter(start)) return false;
    while (!stack.empty()) {
      auto& [task, next] = stack.back();
      if (next < task.invokes.size()) {
        const auto& edge = task.invokes[next++];
        if (!edge.args.Count()) continue;
        task.issues_calls = active;
        if (!enter(edge.callee)) return false;
        continue;
      }
      for (const auto& edge : task.Calls()) {
        // The invoke parser diagnoses missing arguments.
        for (const auto& [port, arg] :
             llvm::zip(edge.callee.ports, edge.args.ports)) {
          if (!framed(port)) continue;
          if (const auto* source = std::get_if<InvokeArguments::Named>(&arg)) {
            if (const auto* parent = source->parameter())
              forwarded.insert(&task.ports.at(*parent));
          }
        }
      }
      task.body = std::make_unique<TaskBody>();
      if (active) uppers_.push_back(task.body.get());
      path.erase(&task);
      stack.pop_back();
    }
    return true;
  };
  if (!visit(top, true)) return false;
  // Unissued definitions stay in the graph. Their own child lists must
  // be acyclic too, without imposing a fabric or frame on live calls.
  for (Function& task : tasks_)
    if (!visit(task, false)) return false;
  if (!PropagateAie(top)) return false;

  // Validate explicit rings on every target. Only XRT moves frames through
  // memory, including on an AI Engine top driven by a Vitis PL kernel.
  const bool vitis = flow_ == FlowTarget::kXilinxVitis;
  // An AI Engine top moves every lane as frames. Its PL shell owns one
  // ring per lane, even though the source declares a single array.
  const auto ring_port = [&](const Port& port) {
    return top.body && framed(port) &&
           (IsSingleStreamPort(port.kind) ||
            (top.target == SynthTarget::Aie && IsStreamArrayPort(port.kind)));
  };
  const auto set_ring = [&](Function& model, Port& param, const auto& ring) {
    if (&model != &top || !ring_port(param))
      return Fail(
          "[[tapa::ring]] at " + ring.loc + " is on '" + param.name + "' of '" +
          model.name +
          "': only a stream argument of the top task that reaches a frame "
          "port has a ring");
    // The 32-bit frame counts wrap: the host takes slot `count % S` and
    // the RTL steps its slots round-robin, which agree across the wrap
    // only when S divides 2^32. On Vitis, the shape register uses the
    // high bit of the slot word for the transfer direction.
    const uint32_t slots = ring.value;
    if (slots == 0 || (slots & (slots - 1)) != 0 ||
        (vitis && slots > INT32_MAX))
      return Fail(
          "[[tapa::ring(" + std::to_string(slots) + ")]] at " + ring.loc +
          ": a ring holds a power-of-two number of frames, so its slots "
          "stay in step when the 32-bit frame count wraps" +
          (vitis ? ". Vitis encodes the slot count in 31 bits" : ""));
    if (vitis) param.ring = slots;
    return true;
  };
  if (!apply(ring_slots_, set_ring)) return false;

  // Check the complete argument span before expanding any channel names.
  // An AI Engine top needs a PL kernel only for frame rings.
  top.host_kernel = flow_ != FlowTarget::kXilinxHls && top.body &&
                    top.target == SynthTarget::HLS;
  uint64_t count = 0;
  for (auto& param : top.ports) {
    if (vitis && ring_port(param) && !param.ring) param.ring = 4;
    count += param.channels;
    if (param.ring) {
      top.host_kernel = true;
      count += 3ULL * param.channels;
    }
  }
  if (count > (uint64_t{1} << 32)) {
    return Fail("top task '" + top.name + "' needs " + std::to_string(count) +
                " kernel arguments; their zero-based IDs must fit in 32 bits");
  }
  return true;
}

bool ProgramBuilder::MergeAndDiscover(const TaskTargets& targets) {
  // Only generated names need to reserve every source guard.
  TaskGuards guards;
  const auto generated = [&](std::string name) {
    if (guards.empty()) {
      for (const auto& [key, def] : functions_)
        if (def.tu) guards.try_emplace(TaskGuardDefine(def.plain_name));
    }
    // HLS changes repeated and final underscores. Each scheduled top
    // also needs a report that fits in a 255-byte file name. Base a
    // short alias on the entry itself so adding an unrelated task cannot
    // redirect a target or tile pin. _h cannot claim an Itanium _Z name.
    constexpr size_t kMaxEntryLength =
        255 - std::string_view(".verbose.sched.rpt.xml").size();
    for (;;) {
      auto guard = TaskGuardDefine(name);
      if (name.size() > kMaxEntryLength || name.back() == '_' ||
          name.find("__") != std::string::npos ||
          !llvm::StringRef(guard).ends_with(name)) {
        name = WithSuffix(kMangledPrefix,
                          "_h" + llvm::utohexstr(llvm::xxh3_64bits(name),
                                                 /*LowerCase=*/true));
      } else if (guards.try_emplace(std::move(guard)).second) {
        return name;
      } else {
        name.insert(0, "tapa_");
      }
    }
  };
  std::map<std::string_view, llvm::SmallPtrSet<Function*, 2>> mapped;
  // Keep every requested spelling, even when a later TU disagrees.
  const auto bind = [&](Function& def, const std::string& name) {
    const auto found = targets.find(name);
    if (!def.internal && found != targets.end())
      mapped[found->first].insert(&def);
  };
  for (auto& [key, def] : functions_) {
    if (!def.tu) continue;
    if (const auto attr = targets_.find(def.Written()); attr != targets_.end())
      def.SetTarget(attr->second.value);
    if (def.internal) continue;
    if (def.is_template_spec) def.name = generated(def.name);
    if (targets.empty()) continue;
    bind(def, def.name);
    bind(def, def.plain_name);
    bind(def, def.readable_name);
  }
  for (const auto& [task, other] : differences_)
    bind(task, other.readable_name);
  // A mapping overrides source annotations. Preserve map order when
  // several spellings select the same definition.
  for (const auto& [name, target] : targets) {
    const auto& matches = mapped[name];
    if (matches.empty())
      return Fail("--target maps '" + name +
                  "', but no task of that name is defined (scanned translation "
                  "units: " +
                  ScannedTus() + ")");
    for (auto* def : matches) def->SetTarget(target);
  }

  // Only the effective target can exempt a software model from agreeing
  // on the level and calls. Its name and signature must still match.
  const auto invoke_list = [](const Callees& names) {
    if (names.empty()) return std::string("no tasks");
    return "'" + llvm::join(names, "', '") + "'";
  };
  for (const auto& [owner, other] : differences_) {
    const Function& first = owner;
    const bool ignored = first.target == SynthTarget::Ignore;
    if (other.changed_signature || (!ignored && other.changed_level))
      return Fail("task '" + first.name +
                  "' is defined differently in two "
                  "translation units: " +
                  other.where + " and " + first.Where() +
                  "; a task sighted in several translation "
                  "units must be identical in each");
    if (!ignored && other.callees) {
      Callees names;
      names.reserve(first.invokes.size());
      for (const auto& edge : first.invokes)
        names.push_back(edge.callee.plain_name);
      return Fail("task '" + first.name +
                  "' builds a different task graph in two "
                  "translation units: " +
                  other.where + " invokes " + invoke_list(*other.callees) +
                  " but " + first.Where() + " invokes " + invoke_list(names) +
                  "; each invoke must agree on its callee, mode, lane count, "
                  "name and port bindings, including FIFO counts and depths");
    }
  }

  // Rules 4 and 5. Internal definitions cannot be tasks. The top must
  // resolve to one external function, and ordinary tasks need unique names.
  const Function* template_top = nullptr;
  llvm::SmallDenseMap<llvm::StringRef, std::pair<Function*, Function*>, 8>
      ordinary;
  for (auto& [key, def] : functions_) {
    if (!def.tu) continue;
    if (def.internal) {
      if (def.level == TaskLevel::kLower) continue;
      return Fail(
          "'" + def.fqn + "' at " + def.loc +
          " builds a tapa::task() but is not an externally linked global "
          "function (static, anonymous namespace, or a member function), "
          "so it can never be a task; give it external linkage");
    }
    // An ignored task's body serves only as its software model.
    if (def.target == SynthTarget::Ignore) def.invokes.clear();
    if (def.is_template_spec || def.pattern) {
      if (def.plain_name == top_ && !template_top) template_top = &def;
    } else {
      auto& [first, second] = ordinary[def.name];
      if (!first)
        first = &def;
      else if (!second)
        second = &def;
    }
  }
  const auto [found, duplicate] = ordinary.lookup(top_);
  if (!found && template_top)
    return Fail("top-level task '" + top_ + "' (defined at " +
                template_top->loc +
                ") is a template; the top must be an ordinary function");
  if (!found)
    return Fail("top-level task '" + top_ +
                "' not found (scanned translation "
                "units: " +
                ScannedTus() + ")");
  if (duplicate)
    return Fail("top-level task '" + top_ + "' has multiple definitions: " +
                found->Where() + " and " + duplicate->Where());
  auto& top = *found;
  if (top.target == SynthTarget::Ignore)
    return Fail("tapa top-level task function cannot be ignored (defined at " +
                top.loc + ")");
  // An AI Engine top is the default for the tasks it invokes; the top
  // itself is the PL kernel unless it needs none (see PropagateAie). A leaf
  // top has nothing to hand the default to, and the PL kernel owns the
  // control interface.
  if (top.target == SynthTarget::Aie && top.level != TaskLevel::kUpper)
    return Fail(
        "top-level task '" + top_ + "' (defined at " + top.loc +
        ") is a leaf and cannot run on the AI Engine: the PL kernel owns the "
        "control interface, so invoke the AI Engine work from an upper top");

  // Appending a new task schedules its calls in breadth-first order.
  top.selected = true;
  tasks_.push_back(top);
  for (size_t i = 0; i < tasks_.size(); ++i) {
    const Function& caller = tasks_[i];
    // Check every TU even when the calls match. Ignored software models
    // can choose their calls freely.
    if (caller.level == TaskLevel::kUpper && !caller.invalid_chain.empty())
      return Fail(
          caller.invalid_chain + ": upper task '" + caller.name +
          (caller.hidden
               ? "' has an invoke that never executes directly in the task "
                 "statement. Check early returns and unevaluated operands. "
                 "Call lambdas directly instead of passing them to helpers"
               : "' invokes a child conditionally or repeatedly. Hardware "
                 "instantiates every child, so execute each invoke exactly "
                 "once and move runtime choices into a leaf task"));
    uint64_t positions = 0;
    for (const auto& edge : caller.invokes) {
      auto& callee = edge.callee;
      // Rule 1: every invoke must resolve to a definition somewhere.
      if (!callee.tu) {
        std::string message =
            "task '" + callee.plain_name + "' is invoked by '" +
            caller.plain_name + "' at " + edge.loc +
            " but has no definition in any scanned translation unit (" +
            ScannedTus() + ")";
        for (const auto& [key2, def] : functions_) {
          if (def.tu && def.fqn == callee.fqn) {
            message +=
                "; a function with the same name but a different "
                "signature is defined at " +
                def.Where();
            break;
          }
        }
        return Fail(std::move(message));
      }
      // Rule 4 (invoked half).
      if (callee.internal)
        return Fail(
            "task '" + callee.name + "' invoked by '" + caller.plain_name +
            "' at " + edge.loc +
            " is not an externally linked free function (static, "
            "anonymous namespace, or a member function); tasks must be");
      // The chain shares one position space across callees. Check it
      // before expanding any replicas into instances in the second pass.
      positions += edge.args.Count();
      if (positions > (uint64_t{1} << 32)) {
        return Fail(
            "task '" + caller.name + "' needs " + std::to_string(positions) +
            " child instances after invoking '" + callee.name + "' at " +
            edge.loc + "; zero-based invocation positions must fit in 32 bits");
      }
      if (callee.selected) continue;
      callee.selected = true;
      if (callee.target == SynthTarget::Ignore)
        callee.level = TaskLevel::kLower;
      if (callee.is_template_spec) callee.invoker = &caller;
      tasks_.push_back(callee);
    }
  }
  // A mapping must name a task of this graph: one naming a helper or a
  // task the top never reaches would otherwise be ignored, typo or not.
  for (const auto& [name, matches] : mapped) {
    if (llvm::none_of(matches, [](const auto* def) { return def->selected; }))
      return Fail("--target maps '" + std::string(name) +
                  "', but no task of that name runs "
                  "under the top-level task '" +
                  top_ + "'");
  }
  // Traversal and diagnostics use declaration order, independent of
  // discovery order and the hardware names assigned to specializations.
  std::sort(tasks_.begin(), tasks_.end(), std::less<Function>());
  if (!ResolveHierarchy(top)) return false;

  // Vitis HLS renames a top function whose name begins with '_' (`_Fill`
  // becomes module `p_Fill`), so the task's RTL and reports never appear
  // under its name; mangled task names carry a prefix for the same reason.
  for (const Function& task : tasks_) {
    if (task.name.empty() || task.name.front() != '_' ||
        task.target != SynthTarget::HLS) {
      continue;
    }
    return Fail(
        "task '" + task.name + "' (defined at " + task.loc +
        ") begins with '_': Vitis HLS renames such a module (to 'p_...'), so "
        "its RTL would never appear under the task's name; rename the task");
  }

  // Rule 2, site half: the mirror writes one file per source path, so a
  // task sighted at two distinct sites would need two different rewrites of
  // the same task. A header task sighted by several TUs sits at one site
  // and dedupes; an implicit specialization is sighted at its point of
  // instantiation, which is per-TU by construction and carries no second
  // definition.
  for (const auto& [owner, other] : differences_) {
    const Function& first = owner;
    if (!first.selected || !other.changed_site) continue;
    return Fail("task '" + first.name + "' is defined at two locations: " +
                first.Where() + " and " + other.where +
                "; a task must be defined in exactly one place (a task defined "
                "in a header shared by several translation units is one "
                "definition and merges silently)");
  }

  // A specialization goes by its mangled name. A plain task and a
  // specialization may therefore share a name, but never a guard.
  for (Function& task : tasks_) {
    const auto [first, second] = ordinary.lookup(task.name);
    if (second) {
      return Fail("task '" + task.name + "' re-defined: " + second->Where() +
                  " and " + first->Where() +
                  "; task names must be unique across the program");
    }
    if (task.target == SynthTarget::HLS && task.returns && task.no_exit)
      return Fail("task '" + task.name + "' at " + task.loc +
                  " can return in one translation unit but has no exit path "
                  "in another. Give each shared task the same definition");
    task.tu->owned.push_back(&task);
    const auto* entry = task.IsAieKernel() ? task.EntryOwner() : nullptr;
    by_name_.emplace(task.name, Entry{task, entry});
    BindGuards(task);
    // Which directions the body actually uses is known in pass 2. Reserve
    // both now so that the input file order cannot decide a collision.
    if (!task.IsAieKernel()) continue;
    for (auto& param : task.ports) {
      if (!IsAsyncMmap(param.kind)) continue;
      param.aie_memory = &memories_.emplace_back();
      for (bool writes : {false, true})
        param.aie_memory->movers[writes].name =
            generated(MoverName(task.name, param.name, writes));
    }
  }
  // A duplicate source name takes precedence over a sanitized-key collision.
  for (const Function& task : tasks_)
    if (auto conflict = TaskGuardCollision(guards, task.name))
      return Fail(std::move(*conflict));
  return true;
}

void ProgramBuilder::BindGuards(Function& task) {
  // The AI Engine compiler sets this target macro for every kernel.
  // All Xilinx flows share one PL helper policy and therefore one
  // unconditional fallback, including generated movers and ring kernels.
  if (task.target == SynthTarget::Ignore) {
    helper_guards_[task.target].push_back(TaskGuardDefine(task.name));
  } else {
    if (task.target == SynthTarget::Aie)
      helper_guards_.try_emplace(task.target, 1, "TAPA_TARGET_AIE_");
    if (task.target != SynthTarget::Aie || task.HasPlKernelVariant())
      helper_guards_.try_emplace(SynthTarget::HLS);
  }

  if (!task.is_template_spec) return;
  // Implicit specializations share their primary's body even in files
  // that never instantiate it. An explicit specialization owns its body.
  auto& owner = *task.Written();
  if (!owner.variants) owner.variants = std::make_unique<TargetGuards>();
  // The primary itself is never a graph node. Its source body takes
  // the first selected specialization's name, level and default target.
  if (task.primary &&
      (owner.variants->empty() ||
       std::tie(task.target, task.name) < std::tie(owner.target, owner.name))) {
    owner.name = task.name;
    owner.target = task.target;
    owner.level = task.level;
  }
  // A collision can give a specialization a name unlike its key.
  auto& group = (*owner.variants)[task.target];
  const auto guard = TaskGuardDefine(task.name);
  group.insert(std::lower_bound(group.begin(), group.end(), guard), guard);
}

bool ProgramBuilder::Function::CheckInterface(const clang::FunctionDecl* decl,
                                              bool owner) const {
  // Only the definition needs a complete layout. Equal type names in
  // different files need not imply equal payload widths.
  bool mismatch = false;
  bool names_differ = false;
  for (const auto& [formal, param] : llvm::zip(ports, decl->parameters())) {
    names_differ |= formal.name != param->getName();
    if (!formal.width) continue;
    const auto bits = PortWidth(param, formal.kind);
    if (bits == formal.width || (!bits && !owner)) continue;
    mismatch = true;
    DeclError(param,
              "%0 parameter '%1' of task '%2' has width %3 "
              "bits, but its definition at %4 has width %5 bits")
        << (IsStreamInterface(formal.kind) ? "stream"
            : IsMmapInterface(formal.kind) ? "memory"
                                           : "scalar")
        << formal.name << name << bits << loc << formal.width;
  }
  if (mismatch) return false;
  // The mangled name can describe a dependent type instead of its
  // substitution. Even a declaration without a body must match.
  if (is_template_spec && CanonicalSignature(decl) != signature) {
    DeclError(decl,
              "task '%0' has a different signature from its definition at %1")
        << name << loc;
    return false;
  }
  if (names_differ && decl->isThisDeclarationADefinition()) {
    // A pack can expand one source spelling into several port names.
    const TaskDecl task{*this, decl};
    for (const auto& [indexed, actual, param] :
         llvm::zip(ports, IndexPorts(decl), decl->parameters())) {
      if (indexed.name != actual.name &&
          (indexed.GraphPortCount() || !task.Omits(param)))
        DeclError(param, "port '%0' of task '%1' was named '%2' at %3")
            << actual.name << name << indexed.name << Where();
    }
  }
  return true;
}

bool ProgramBuilder::BindTasks(TuIndex& tu) {
  bool compatible = true;
  for (auto& [key, source] : tu.visible) {
    if (!source.decl) continue;
    auto& task = source.task;
    const auto* def = source.decl;
    if (task.variants && def->getDescribedFunctionTemplate()) {
      // A specialization may be instantiated here without a local invoke.
      if (units_.size() > 1) {
        for (const auto* local :
             def->getDescribedFunctionTemplate()->specializations()) {
          const auto* sighting = tu.Lookup(local);
          if (sighting && !sighting->decl && sighting->task.selected)
            compatible &= tu.BindInterface(*sighting, local);
        }
      }
      // Rebind the unexpanded parameters for this declaration. Another
      // TU can spell the same primary's parameter names differently.
      auto& ports = task.ports;
      ports = IndexPorts(def);
      for (unsigned i = 0; i < ports.size(); ++i) {
        const auto frame = frame_sizes_.find({task, i});
        if (frame != frame_sizes_.end()) ports[i].frame = frame->second.value;
      }
    }
    if (!task.selected) continue;
    if (def->isThisDeclarationADefinition() &&
        task.target != SynthTarget::Ignore)
      DiagnoseTaskBody(source);
    compatible &= tu.BindInterface(source, def);
    if (task.is_template_spec && task.level == TaskLevel::kLower &&
        task.call_name.empty())
      task.call_name = task.TemplateCallName(def);
    tu.outputs.push_back(&source);
  }
  llvm::sort(tu.outputs,
             [](auto* a, auto* b) { return a->task.name < b->task.name; });
  return compatible;
}

bool ProgramBuilder::FillOwnedTasks(TuIndex& tu) {
  auto& ctx = tu.ctx;
  for (auto* owner : tu.unit.owned) {
    auto& task = *owner;
    const auto* source = tu.Definition(task);
    // A declaration or a template pattern suffices to guard a shared
    // header. The owner needs the concrete definition it indexed.
    if (!source || source->decl->isFunctionTemplateSpecialization() !=
                       task.is_template_spec) {
      ErrorAt(ctx, {},
              "task '%0' lost its definition at %1 between compiler passes")
          << task.name << task.loc;
      return false;
    }
    const auto* local = source->decl;
    CompletePorts(local, task);
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) return false;
    if (task.target == SynthTarget::Aie) FillAieTask(task, local);
    // An ignored task's body is only its software model, free to invoke.
    if (task.target != SynthTarget::Ignore && !ParseTaskBody(*source) &&
        !ctx.getDiagnostics().hasFatalErrorOccurred()) {
      DeclError(local, "task '%0' changed its invokes between compiler passes")
          << task.name;
      return false;
    }
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) return false;
  }
  if (stream_closes_) stream_closes_->Collect(tu);
  return true;
}

std::optional<std::string> ProgramBuilder::Run(const TaskTargets& targets,
                                               bool single, bool vendor_scan,
                                               clang::DiagnosticConsumer* diags,
                                               RunTool run) {
  std::vector<std::string> commands;
  const auto parse = [&](SourcePass pass) {
    bool ok = true;
    size_t command = 0;
    const auto inspect = [&](auto& ctx, const auto& log, const auto* tokens) {
      const auto ordinal = command++;
      if (single) {
        if (ordinal) return;
      } else if (pass != SourcePass::kRewrite) {
        commands.emplace_back(MainFile(ctx));
      } else if (ordinal >= commands.size() ||
                 commands[ordinal] != MainFile(ctx)) {
        ok = Fail("compile command changed between compiler passes for '" +
                  MainFile(ctx).str() + "'");
        return;
      }
      const bool done =
          ProcessTu(ctx, pass, log, tokens, single ? &targets : nullptr);
      if (single || pass == SourcePass::kRewrite) ok &= done;
    };
    if (!RunSource(run, pass, single, diags, inspect) || !ok) return false;
    return command == (single ? 1 : commands.size()) ||
           Fail("compile command count changed between compiler passes");
  };
  if (!parse(vendor_scan ? SourcePass::kVendorIndex : SourcePass::kIndex))
    return std::nullopt;
  const auto replayed = [&](const auto& entry) {
    return entry.second.replayed ||
           Fail(entry.second.loc +
                ": task annotation disappeared between compiler passes");
  };
  if (!single && (!MergeAndDiscover(targets) || !parse(SourcePass::kRewrite) ||
                  !llvm::all_of(targets_, replayed) ||
                  !llvm::all_of(frame_sizes_, replayed) ||
                  !llvm::all_of(ring_slots_, replayed)))
    return std::nullopt;
  return Emit();
}

bool ProgramBuilder::ProcessTu(clang::ASTContext& ctx, SourcePass pass,
                               const std::vector<IncludeDirective>& log,
                               const TokenRecording* recording,
                               const TaskTargets* merge) {
  auto files = MirrorFiles(ctx, tree_writer_.main_files(), log);
  const bool index = pass != SourcePass::kRewrite;
  TuIndex tu(*this, ctx, tree_writer_.Index(files), pass, merge != nullptr);
  if (index && (!merge || ctx.getDiagnostics().hasErrorOccurred() ||
                !MergeAndDiscover(*merge)))
    return false;
  if (!recording) return Fail("rewriting requires recorded source tokens");
  // A caller can bind a constant where a conflicting definition expects a
  // stream. Finish checking the interfaces before decoding any operands.
  if (!BindTasks(tu) || !FillOwnedTasks(tu)) return false;

  EditSink edits(ctx, std::move(files), *recording);
  std::string error;
  if (!tree_writer_.AddTu(
          edits, log, [&](EditSink& sink) { RewriteTreeFiles(tu, sink); },
          &error)) {
    ErrorAt(ctx,
            ctx.getSourceManager().getLocForStartOfFile(
                ctx.getSourceManager().getMainFileID()),
            "rewritten-tree emission failed: %0")
        << error;
    return false;
  }
  for (const auto& file : edits.buffers()) ReportLeakedAttrs(file.first, ctx);
  return true;
}

bool ProgramBuilder::CheckAieEot() {
  // A PL task that closes a stream feeding an AI Engine task would put an
  // end-of-transmission token on it; the AI Engine reads that as data.
  if (!stream_closes_) return true;
  stream_closes_->Resolve();
  // Each middle port has one child endpoint. Follow it once in
  // children-first order, preserving the immediate endpoints of FIFOs.
  const auto follow = [](const Endpoint& end) -> const Endpoint& {
    if (!end.task->body) return end;
    const auto& ports = end.task->body->forwarded;
    const auto child = ports.find(end.port);
    if (child == ports.end()) return end;
    const auto& next = child->second;
    return IsInputStream(next.Formal().kind) == IsInputStream(end.Formal().kind)
               ? next
               : end;
  };
  for (auto* upper : uppers_)
    for (auto& [port, endpoint] : upper->forwarded) endpoint = follow(endpoint);

  for (const Function& task : tasks_) {
    if (!task.issues_calls) continue;
    for (const auto& [fifo, stream] : task.body->streams) {
      if (!stream.produced_by || !stream.consumed_by) continue;
      const auto& producer = *stream.produced_by;
      const auto* reader = follow(*stream.consumed_by).task;
      if (!reader->IsAieKernel() || !stream_closes_->Closed(follow(producer)))
        continue;
      const auto port =
          producer.Formal().NameAt(producer.port.second.value_or(0));
      return Fail("task '" + producer.task->name + "' closes its stream '" +
                  port + "', which feeds the AI Engine task '" + reader->name +
                  "' through '" + fifo + "' in '" + task.name +
                  "'; AI Engine streams carry no end-of-transmission token, so "
                  "send an element count instead of closing the stream");
    }
  }
  return true;
}

const TaskModel* ProgramBuilder::FindTask(const std::string& name) const {
  const auto it = by_name_.find(name);
  return it == by_name_.end() ? nullptr : &it->second.model;
}

std::optional<std::string> ProgramBuilder::Emit() {
  if (!CheckAieEot()) return std::nullopt;
  std::string graph;
  try {
    graph = EmitJson();
  } catch (const nlohmann::json::type_error& e) {
    Fail("cannot encode task graph as JSON: " + std::string(e.what()));
    return std::nullopt;
  }
  std::string error;
  if (!tree_writer_.Write(&error)) {
    Fail("cannot write the rewritten source tree to -emit-dir " +
         tree_writer_.out_root() + ": " + error);
    return std::nullopt;
  }
  return graph;
}

using nlohmann::json;

// The producer of tapa-ir's TaskGraph. The conformance test parses
// this exact output with the Rust schema and checks its version.
static constexpr int kSchemaVersion = 4;

// Let the serializer handle nested maps and arrays, including empty
// groups. Only the element types know the task graph's wire fields.
static void AppendPort(json& ports, const Port& port, uint32_t lane) {
  auto& j = ports.emplace_back();
  j["cat"] = TapaKindCat(port.kind);
  j["name"] = port.ExpandsInGraph() ? port.NameAt(lane) : port.name;
  j["type"] = port.GraphType();
  j["width"] = port.width;
  if (port.IsArray() && !port.ExpandsInGraph()) j["chan_count"] = port.channels;
  if (port.chan_size) j["chan_size"] = *port.chan_size;
  if (port.frame) j["frame"] = *port.frame;
  if (port.ring) j["ring"] = *port.ring;
  // An empty object distinguishes an idle port from missing analysis.
  if (port.aie_memory) j["aie_movers"] = json::object();
  for (bool writes : {false, true})
    if (auto* mover = port.UsedMover(writes))
      j["aie_movers"][writes ? "writes" : "reads"] = mover->name;
}

static void to_json(json& j, const ConstantArg& arg) {
  j["width"] = arg.width;
  j["value"] = arg.value;
}

static void to_json(json& j, const Instance& inst) {
  j["step"] = inst.Step();
  j["position"] = inst.position;
  if (auto name = inst.Name()) j["name"] = std::move(*name);
  auto& args = j["args"] = json::object();
  for (const auto& [formal, source] : inst.Bindings()) {
    if (std::holds_alternative<std::monostate>(source)) continue;
    const auto* category = TapaKindCat(ChannelKind(formal.kind));
    for (uint32_t lane = 0; lane < formal.ArgumentCount(); ++lane) {
      auto& arg = args[formal.NameAt(lane)];
      arg["cat"] = category;
      if (const auto* bits = std::get_if<ConstantArg>(&source))
        arg["arg"] = *bits;
      else
        arg["arg"] = std::get<NamedArg>(source).NameAt(lane);
    }
  }
}

static void to_json(json& j, const Endpoint& endpoint) {
  j = {endpoint.task->name, endpoint.index};
}

static void to_json(json& j, const StreamDecl& stream) {
  // An absent depth identifies an external FIFO on the kernel boundary.
  if (stream.depth) j["depth"] = stream.depth;
  if (stream.produced_by) j["produced_by"] = *stream.produced_by;
  if (stream.consumed_by) j["consumed_by"] = *stream.consumed_by;
}

std::string ProgramBuilder::EmitJson() const {
  json tree_srcs = json::array();
  for (const std::string& src : tree_writer_.main_files()) {
    tree_srcs.push_back(tree_writer_.MainFileKey(src));
  }
  auto dirs = tree_writer_.ExternalBuckets();
  dirs.insert(dirs.begin(), "");
  const json tree_include_dirs = dirs;

  json out = {{"schema_version", kSchemaVersion},
              {"top", top_},
              {"target", FlowStr(flow_)}};
  auto& tasks = out["tasks"] = json::object();
  for (const auto& [name, entry] : by_name_) {
    const auto& model = entry.model;
    auto& t = tasks[name];
    // HLS builds the whole tree except a standalone mover in a shared
    // header. An AI Engine kernel includes just the TU
    // that provides its entry point. An implicit instantiation uses its
    // invoker's template wrapper. An explicit specialization owns its body.
    if (entry.owner) {
      if (!model.call_name.empty()) {
        if (model.HasFrame())
          t["aie_entry"] = entry.owner->entry_scope + model.name;
        else if (model.call_name != model.readable_name)
          t["aie_entry"] = model.call_name;
      }
      const auto& file = entry.owner->tu->file;
      t["srcs"] = json::array({tree_writer_.MainFileKey(CanonicalPath(file))});
    } else {
      t["srcs"] = tree_srcs;
    }
    t["include_dirs"] = tree_include_dirs;
    t["defines"] = json::array({TaskGuardDefine(model.name)});
    if (model.HasPlKernelVariant()) {
      t["pl_kernel_defines"] = json::array({PlKernelGuardDefine(model.name)});
    }
    t["level"] = LevelStr(model.level);
    t["synth"] = clang::TapaTargetAttr::ConvertTargetTypeToStr(model.target);
    t["readable_name"] = model.readable_name;
    auto& ports = t["ports"] = json::array();
    for (const auto& port : model.ports)
      for (uint32_t i = 0; i < port.GraphPortCount(); ++i)
        AppendPort(ports, port, i);
    if (model.aie_stack_bytes > 0) {
      t["aie_stack_bytes"] = model.aie_stack_bytes;
    }
    if (model.body) {
      auto& children = t["tasks"] = json::object();
      for (const auto& [child, instances] : model.body->instances)
        children[child->name] = instances;
      t["fifos"] = model.body->streams;
    }
  }
  return out.dump();
}

}  // namespace tapa::cc
