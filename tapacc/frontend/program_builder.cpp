#include "program_builder.h"

#include <algorithm>
#include <queue>
#include <set>
#include <tuple>

#include "clang/Basic/SourceManager.h"
#include "llvm/Support/ErrorHandling.h"
#include "llvm/Support/raw_ostream.h"

#include "aie_check.h"
#include "build_program.h"
#include "classify.h"
#include "codegen/aie.h"
#include "codegen/conventions.h"
#include "codegen/ignore.h"
#include "codegen/rewrite.h"
#include "codegen/schema_fields.h"
#include "codegen/tree_writer.h"
#include "codegen/xilinx.h"
#include "diag.h"
#include "discover.h"
#include "invoke_parser.h"
#include "names.h"
#include "ports.h"
#include "type_args.h"

namespace tapa::cc {

namespace {

// "file:line:col" as the user wrote it. Locations outlive their TU only in
// this rendered form, so every merge diagnostic carries these strings.
std::string PresumedLocString(const clang::ASTContext& ctx,
                              clang::SourceLocation loc) {
  const clang::PresumedLoc presumed =
      ctx.getSourceManager().getPresumedLoc(loc);
  if (!presumed.isValid()) return "<unknown location>";
  return std::string(presumed.getFilename()) + ":" +
         std::to_string(presumed.getLine()) + ":" +
         std::to_string(presumed.getColumn());
}

// The definition's canonical path + file offset: the site identity behind
// the "one task, one definition site" rule. Distinct from the identity key
// on purpose -- a declaration and the definition it announces share a key
// but never a site, and the site is only compared between two definitions.
std::string DefinitionSite(const clang::FunctionDecl* func) {
  const clang::SourceManager& sm = func->getASTContext().getSourceManager();
  const clang::SourceLocation loc = sm.getExpansionLoc(func->getLocation());
  const clang::FileID file = sm.getFileID(loc);
  const clang::OptionalFileEntryRef entry = sm.getFileEntryRefForID(file);
  const std::string path = entry ? CanonicalPath(entry->getName())
                                 : CanonicalPath(sm.getFilename(loc));
  return path + ":" + std::to_string(sm.getFileOffset(loc));
}

const char* LevelStr(TaskLevel level) {
  return level == TaskLevel::kUpper ? "upper" : "lower";
}

// Maps the per-task synthesis policy to its wire string. tapa-ir's SynthTarget
// is closed over {"hls", "ignore", "aie"}, so both HLS and Vitis tasks
// collapse to "hls": the per-task field only says how to build the task. The
// flow itself is emitted once at the graph root (see FlowStr).
const char* SynthStr(SynthTarget target) {
  switch (target) {
    case SynthTarget::kIgnore:
      return "ignore";
    case SynthTarget::kAie:
      return "aie";
    case SynthTarget::kXilinxHls:
    case SynthTarget::kXilinxVitis:
    case SynthTarget::kXilinxSlash:
      return "hls";
  }
  // Unreachable for a valid enumerator; keeps -Wswitch (not -Wswitch-default)
  // free to flag a future enumerator that needs a policy decision here.
  return "hls";
}

// Wire string for the root-level vendor flow. Kebab-case, unlike the
// per-task policy above.
const char* FlowStr(SynthTarget default_target) {
  switch (default_target) {
    case SynthTarget::kXilinxHls:
      return "xilinx-hls";
    case SynthTarget::kXilinxVitis:
      return "xilinx-vitis";
    case SynthTarget::kXilinxSlash:
      return "xilinx-slash";
    case SynthTarget::kIgnore:
    case SynthTarget::kAie:
      break;
  }
  return "xilinx-hls";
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

// The ports of a mover (tapa/base/mover.h) serving one direction of the AI
// Engine task's async_mmap port `memory`: a write request and its data share
// the request channel.
std::vector<Port> MoverPorts(const Port& memory, bool writes, bool responses) {
  std::vector<Port> ports{
      {"mem", TapaKind::kAsyncMmap, memory.ctype, memory.width}};
  // Both the write header and a data element occupy whole transfers.
  const Port request{"requests", TapaKind::kIStream, "tapa::burst", 128};
  if (writes) {
    if (memory.width > request.width) {
      ports.push_back(request);
    } else {
      ports.push_back(
          {"requests", TapaKind::kIStream, memory.ElementType(), memory.width});
    }
    if (responses)
      ports.push_back({"responses", TapaKind::kOStream, "uint32_t", 32});
  } else {
    ports.push_back(request);
    ports.push_back(
        {"data", TapaKind::kOStream, memory.ElementType(), memory.width});
  }
  return ports;
}

// The TU id of `file` in the TU table, or -1 when never registered.
int FindTu(const std::vector<std::string>& tu_files, const std::string& file) {
  for (size_t i = 0; i < tu_files.size(); ++i) {
    if (tu_files[i] == file) return static_cast<int>(i);
  }
  return -1;
}

}  // namespace

ProgramBuilder::ProgramBuilder(std::string top, SynthTarget default_target,
                               TreeConfig tree)
    : top_(std::move(top)),
      default_target_(default_target),
      tree_writer_(std::make_unique<TreeWriter>(std::move(tree.out_root),
                                                std::move(tree.main_files))) {}

ProgramBuilder::~ProgramBuilder() = default;
ProgramBuilder::ProgramBuilder(ProgramBuilder&&) noexcept = default;
ProgramBuilder& ProgramBuilder::operator=(ProgramBuilder&&) noexcept = default;

ProgramBuilder::DefSighting ProgramBuilder::MakeFacts(
    FunctionNames& names, const clang::FunctionDecl* def,
    const FunctionName& name, int tu) const {
  DefSighting sighting;
  const auto& ctx = names.ctx;
  sighting.tu = tu;
  sighting.fqn = name.fqn;
  sighting.plain_name = name.plain;
  sighting.parameters = TaskParameters(def);
  sighting.is_spec = def->isFunctionTemplateSpecialization();
  sighting.implicit_spec =
      sighting.is_spec &&
      def->getTemplateSpecializationKind() == clang::TSK_ImplicitInstantiation;
  sighting.pattern = def->isDependentContext();
  sighting.key = name.key;
  sighting.site = DefinitionSite(def);
  if (sighting.is_spec) {
    sighting.signature = CanonicalSignature(def);
    if (const clang::FunctionDecl* pattern =
            def->getTemplateInstantiationPattern()) {
      sighting.primary_key = names.Get(pattern).key;
      // Substitution retains the source location of each parameter, even
      // when the selected declaration renames it or expands a pack.
      std::map<clang::SourceLocation, unsigned> positions;
      for (const auto* decl : pattern->redecls())
        for (const auto* param : decl->parameters())
          positions.emplace(param->getLocation(),
                            param->getFunctionScopeIndex());
      for (const auto* param : def->parameters())
        sighting.primary_params.push_back(positions.at(param->getLocation()));
    }
  }
  sighting.name = sighting.is_spec ? name.mangled : name.plain;
  llvm::raw_string_ostream readable(sighting.readable_name);
  def->getNameForDiagnostic(readable, ctx.getPrintingPolicy(),
                            /*Qualified=*/true);
  sighting.internal = name.internal;
  sighting.loc = PresumedLocString(ctx, def->getLocation());
  return sighting;
}

void ProgramBuilder::IndexAnnotations(const std::string& key,
                                      const clang::FunctionDecl* func) {
  const auto& ctx = func->getASTContext();
  const auto record = [&](auto& table, const auto& id, const auto* attr,
                          auto value, const char* name) {
    const auto [it, inserted] = table.try_emplace(
        id, Annotation<decltype(value)>{
                value, PresumedLocString(ctx, attr->getLocation())});
    if (!inserted && it->second.value != value) {
      ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                       attr->getLocation(),
                       "[[tapa::%0]] of '%1' differs from the one at %2; "
                       "give every declaration of a task the same %0")
          << name << func->getQualifiedNameAsString() << it->second.loc;
    }
  };
  for (const auto* decl : func->redecls()) {
    for (const auto* attr : decl->specific_attrs<clang::TapaTargetAttr>())
      record(targets_, key, attr, ResolveTarget(*attr, default_target_),
             "target");
    for (const auto* param : decl->parameters()) {
      if (!param->hasAttrs()) continue;
      const ParameterKey id{key, param->getFunctionScopeIndex()};
      for (const auto* attr : param->specific_attrs<clang::TapaFrameAttr>())
        record(frame_sizes_, id, attr, attr->getSize(), "frame");
      for (const auto* attr : param->specific_attrs<clang::TapaRingAttr>())
        record(ring_slots_, id, attr, attr->getSlots(), "ring");
    }
  }
}

// Start with every written declaration. Follow selected calls as well:
// implicit specializations have no spelling, and a definition outside
// the mirror must reach the rewriter for its non-mirrored file diagnostic.
std::map<std::string, const clang::FunctionDecl*> ProgramBuilder::ScanFunctions(
    FunctionNames& names, std::vector<const clang::FunctionDecl*> funcs,
    std::optional<int> index_tu) {
  std::map<std::string, const clang::FunctionDecl*> visible;
  ReturnCache returns;
  for (size_t i = 0; i < funcs.size(); ++i) {
    const auto* func = funcs[i];
    const auto& name = names.Get(func);
    auto [it, inserted] = visible.try_emplace(name.key, func);
    if (index_tu && inserted) IndexAnnotations(it->first, func);
    if (!func->isThisDeclarationADefinition()) continue;
    if (!inserted && it->second->isThisDeclarationADefinition()) continue;
    it->second = func;
    const auto* task = GetTapaTaskObject(func->getBody());
    DefSighting* caller = nullptr;
    if (index_tu) {
      caller = &defs_[name.key].emplace_back(
          MakeFacts(names, func, name, *index_tu));
      caller->task_shaped = task != nullptr;
      caller->returns = !task && !caller->pattern && CanReturn(func, returns);
    }

    // A mapping can re-enable a source-ignored upper, including a template
    // that instantiates another task.
    for (const auto* invoke : GetInvokes(task)) {
      const auto* callee = InvokeCallee(invoke);
      if (!callee) continue;
      if (callee->isThisDeclarationADefinition() ||
          callee->isFunctionTemplateSpecialization())
        funcs.push_back(callee);
      if (!caller) continue;
      const auto& child = names.Get(callee);
      caller->invokes.push_back(
          {child.key, child.fqn, child.plain,
           PresumedLocString(names.ctx, invoke->getArg(0)->getBeginLoc()),
           InvokeArguments(invoke, func, callee)});
    }
  }
  return visible;
}

int ProgramBuilder::RegisterTu(const std::string& file) {
  if (const int tu = FindTu(tu_files_, file); tu >= 0) return tu;
  tu_files_.push_back(file);
  return static_cast<int>(tu_files_.size() - 1);
}

int ProgramBuilder::TuOf(const std::string& file) const {
  const int tu = FindTu(tu_files_, file);
  if (tu < 0) {
    llvm::report_fatal_error(
        "ProgramBuilder: RewriteTreeTu called on a TU that IndexTu never saw");
  }
  return tu;
}

// The scanned-TU list every "found nothing anywhere" diagnostic carries.
std::string ProgramBuilder::ScannedTus() const {
  std::string scanned;
  for (const std::string& file : tu_files_) {
    if (!scanned.empty()) scanned += ", ";
    scanned += file;
  }
  return scanned;
}

void ProgramBuilder::Fail(std::string message) {
  errors_.push_back(std::move(message));
}

std::set<clang::FileID> ProgramBuilder::TreeFiles(
    clang::ASTContext& ctx, const std::vector<IncludeDirective>& log) const {
  std::set<clang::FileID> files;
  for (const auto& [path, file] :
       MirrorFiles(ctx, tree_writer_->main_files(), log)) {
    (void)path;
    files.insert(file.begin(), file.end());
  }
  return files;
}

void ProgramBuilder::IndexTu(clang::ASTContext& ctx,
                             const std::vector<IncludeDirective>& log,
                             CallCheck check) {
  FunctionNames names(ctx);
  ScanFunctions(
      names, CollectSourceFunctions(ctx, TreeFiles(ctx, log), nullptr, check),
      RegisterTu(names.main_file));
}

void ProgramBuilder::SetTaskTargets(
    std::map<std::string, SynthTarget> targets) {
  task_targets_ = std::move(targets);
}

bool ProgramBuilder::ApplyTaskAnnotations() {
  // A `--task-target` mapping wins over the source attribute, so one source
  // builds both PL-only and PL+AI Engine. It is applied to every sighting
  // before any merge rule reads a task's level or target.
  for (const auto& [name, target] : task_targets_) {
    bool matched = false;
    for (auto& [key, sightings] : defs_) {
      for (DefSighting& sighting : sightings) {
        if (sighting.internal || !sighting.Matches(name)) continue;
        matched = true;
        sighting.target = target;
      }
    }
    if (!matched) {
      Fail("--target maps '" + name +
           "', but no task of that name is defined (scanned translation "
           "units: " +
           ScannedTus() + ")");
      return false;
    }
  }
  for (auto& [key, sightings] : defs_) {
    // A specialization may inherit attributes from just one redeclaration.
    // Bind the primary's merged annotations, including in a different TU.
    const auto& spec = sightings.front();
    for (unsigned i = 0; i < spec.primary_params.size(); ++i) {
      for (auto* attrs : {&frame_sizes_, &ring_slots_}) {
        const auto attr =
            attrs->find({spec.primary_key, spec.primary_params[i]});
        if (attr != attrs->end())
          attrs->try_emplace(ParameterKey{key, i}, attr->second);
      }
    }
    const auto target =
        targets_.find(spec.primary_key.empty() ? key : spec.primary_key);
    for (auto& def : sightings) {
      if (!def.target && target != targets_.end())
        def.target = target->second.value;
      // An ignored task's body serves only as its software model.
      if (def.target == SynthTarget::kIgnore) def.invokes.clear();
    }
  }
  return true;
}

bool ProgramBuilder::PropagateAie(MergedTask& top, bool aie_top) {
  // A task with an explicit target keeps it and passes it down. The top
  // can set a default even if it needs the PL control interface itself.
  // Visit the nearest explicit defaults first for a stable conflict site.
  const auto aie_scope = [&](const MergedTask& task) {
    return (&task == &top && aie_top) || task.model.target == SynthTarget::kAie;
  };
  std::queue<const MergedTask*> work;
  for (const auto& [key, task] : tasks_)
    if (!task.calls.empty() && aie_scope(task)) work.push(&task);
  std::map<const MergedTask*, const MergedTask*> inherited_from;
  while (!work.empty()) {
    const auto& parent = *work.front();
    work.pop();
    for (const auto& [edge, child] : parent.calls) {
      if (child.source->target || child.model.target == SynthTarget::kAie)
        continue;
      child.model.target = SynthTarget::kAie;
      inherited_from.emplace(&child, &parent);
      if (!child.calls.empty()) work.push(&child);
    }
  }
  // One task runs on one fabric. Check inherited defaults against every
  // other caller in stable declaration order.
  bool pl_below = false;
  for (const auto& [key, task] : tasks_) {
    for (const auto& [edge, child] : task.calls) {
      if (child.model.target != SynthTarget::kAie) pl_below = true;
      if (child.model.IsAieKernel() && !stream_closes_)
        stream_closes_ = std::make_unique<StreamCloses>();
      if (aie_scope(task)) continue;
      const auto parent = inherited_from.find(&child);
      if (parent == inherited_from.end()) continue;
      Fail("task '" + child.model.name + "' inherits the AI Engine from '" +
           parent->second->model.name +
           "' but is also invoked by the PL task '" + task.source->plain_name +
           "' at " + edge.loc + "; give it a target with [[tapa::target]] " +
           "or --target so it runs on one fabric");
      return false;
    }
  }
  // An AI Engine top needs no PL kernel when no task below it runs on the
  // PL and it takes no memory, which only PL movers serve: it stays on the
  // AI Engine, its stream arguments GMIOs and its scalars runtime
  // parameters.
  const auto& parameters = top.model.parameters;
  if (aie_top && !pl_below &&
      std::none_of(parameters.begin(), parameters.end(),
                   [](const auto& p) { return IsMmapInterface(p.kind); })) {
    top.model.target = SynthTarget::kAie;
  }
  return true;
}

bool ProgramBuilder::ResolveHierarchy(const std::string& top_key,
                                      bool aie_top) {
  for (const auto& [id, frame] : frame_sizes_) {
    const auto it = tasks_.find(id.first);
    if (it == tasks_.end()) continue;
    auto& model = it->second.model;
    auto& param = model.parameters.at(id.second);
    if (model.level != TaskLevel::kLower || !IsSingleStreamPort(param.kind) ||
        frame.value <= 0) {
      Fail(frame.loc +
           ": [[tapa::frame(N)]] needs a positive N on a "
           "tapa::istream or tapa::ostream parameter of a leaf task ('" +
           param.name + "' of task '" + model.name + "')");
      return false;
    }
    param.frame = frame.value;
  }

  // A task's frame ports are known once all children have been visited.
  // Use an explicit stack so task depth is independent of the C++ stack.
  struct Cursor {
    MergedTask& task;
    size_t next = 0;
  };
  using FramePorts = std::set<unsigned>;
  std::map<const MergedTask*, std::optional<FramePorts>> frames;
  const auto visit = [&](MergedTask& start, bool active) {
    if (frames.count(&start)) return true;
    std::vector<Cursor> stack{{start}};
    while (!stack.empty()) {
      auto& [task, next] = stack.back();
      auto& result = frames[&task];
      const auto& edges = task.source->invokes;
      if (next < edges.size()) {
        const auto& edge = edges[next++];
        if (!InvokeCount(edge.args.repeat)) continue;
        auto& child = tasks_.at(edge.callee_key);
        if (active) task.calls.push_back({edge, child});
        const auto it = frames.find(&child);
        if (it == frames.end()) {
          stack.push_back({child});
        } else if (!it->second) {
          Fail("task invocation cycle reaches '" + edge.callee_key + "'");
          return false;
        }
        continue;
      }

      auto& ports = result.emplace();
      const auto& model = task.model;
      const auto& parameters = model.parameters;
      for (unsigned i = 0; i < parameters.size(); ++i) {
        if (IsFramesPort(parameters[i].kind) || parameters[i].frame)
          ports.insert(i);
      }
      for (const auto& [edge, child] : task.calls) {
        for (unsigned i : *frames.at(&child)) {
          // The invoke parser diagnoses missing arguments.
          if (i >= edge.args.ports.size()) continue;
          if (const auto* source = std::get_if<InvokeArguments::Named>(
                  &edge.args.ports[i].binding)) {
            if (const auto* parent = source->parameter()) ports.insert(*parent);
          }
        }
      }
      if (active && model.level == TaskLevel::kUpper) uppers_.push_back(&model);
      stack.pop_back();
    }
    return true;
  };
  auto& root = tasks_.at(top_key);
  if (!visit(root, true)) return false;
  // Unissued definitions stay in the graph. Their own child lists must
  // be acyclic too, without imposing a fabric or frame on live calls.
  for (auto& [key, task] : tasks_)
    if (!visit(task, false)) return false;
  if (!PropagateAie(root, aie_top)) return false;
  const auto& top_frames = *frames.at(&root);

  // Validate explicit rings on every target. Only XRT moves frames through
  // memory, including on an AI Engine top driven by a Vitis PL kernel.
  auto& top = root.model;
  const auto target = top.target;
  const bool vitis = target == SynthTarget::kXilinxVitis ||
                     (target == SynthTarget::kAie &&
                      default_target_ == SynthTarget::kXilinxVitis);
  // An AI Engine top moves every lane as frames. Its PL shell owns one
  // ring per lane, even though the source declares a single array.
  const auto ring_port = [target](TapaKind kind) {
    return IsSingleStreamPort(kind) ||
           (target == SynthTarget::kAie && IsStreamArrayPort(kind));
  };
  for (const auto& [id, ring] : ring_slots_) {
    const auto it = tasks_.find(id.first);
    if (it == tasks_.end()) continue;
    auto& model = it->second.model;
    auto& param = model.parameters.at(id.second);
    if (id.first != top_key || model.level != TaskLevel::kUpper ||
        !ring_port(param.kind) || !top_frames.count(id.second)) {
      Fail("[[tapa::ring]] at " + ring.loc + " is on '" + param.name +
           "' of '" + model.name +
           "': only a stream argument of the top task that reaches a frame "
           "port has a ring");
      return false;
    }
    // The 32-bit frame counts wrap: the host takes slot `count % S` and
    // the RTL steps its slots round-robin, which agree across the wrap
    // only when S divides 2^32. On Vitis, the shape register uses the
    // high bit of the slot word for the transfer direction.
    const uint32_t slots = ring.value;
    if (slots == 0 || (slots & (slots - 1)) != 0 ||
        (vitis && slots > INT32_MAX)) {
      Fail("[[tapa::ring(" + std::to_string(slots) + ")]] at " + ring.loc +
           ": a ring holds a power-of-two number of frames, so its slots "
           "stay in step when the 32-bit frame count wraps" +
           (vitis ? ". Vitis encodes the slot count in 31 bits" : ""));
      return false;
    }
    if (vitis) param.ring = slots;
  }
  if (vitis && top.level == TaskLevel::kUpper) {
    for (const unsigned index : top_frames) {
      auto& param = top.parameters.at(index);
      if (ring_port(param.kind) && !param.ring) param.ring = 4;
    }
  }

  // Check the complete argument span before expanding any channel names.
  // kernel.xml gives even a zero-channel port one ID. An empty mmaps
  // contributes no ports at all. Each ring appends three more registers.
  const bool xml = default_target_ == SynthTarget::kXilinxVitis ||
                   default_target_ == SynthTarget::kXilinxSlash;
  uint64_t count = 0;
  for (const auto& param : top.parameters) {
    count += param.channels;
    if (xml && !param.channels && param.kind != TapaKind::kMmaps) ++count;
    if (xml && param.ring) count += 3ULL * param.channels;
  }
  if (count > (uint64_t{1} << 32)) {
    Fail("top task '" + top.name + "' needs " + std::to_string(count) +
         " kernel arguments; their zero-based IDs must fit in 32 bits");
    return false;
  }
  return true;
}

bool ProgramBuilder::MergeAndDiscover() {
  // Generated wrappers and movers share the source functions' namespace.
  // Reserve their guards in canonical order, before choosing any TU owner.
  std::set<std::string> guards;
  for (const auto& [key, sightings] : defs_)
    guards.insert(TaskGuardDefine(sightings.front().plain_name));
  const auto generated = [&](std::string name) {
    while (!guards.insert(TaskGuardDefine(name)).second)
      name.insert(0, "tapa_");
    return name;
  };
  for (auto& [key, sightings] : defs_) {
    const auto& def = sightings.front();
    if (!def.is_spec || def.internal) continue;
    const auto name = generated(def.name);
    for (auto& sighting : sightings) sighting.name = name;
  }
  if (!ApplyTaskAnnotations()) return false;

  // An upper body becomes a shell in the mirror. Compare each TU's
  // selected invokes before taking the owner's graph and ring routes.
  auto invoke_list = [](const std::vector<InvokeEdge>& invokes) {
    if (invokes.empty()) return std::string("no tasks");
    std::string list;
    for (const auto& invoke : invokes) {
      if (!list.empty()) list += ", ";
      list += "'" + invoke.callee_name + "'";
    }
    return list;
  };
  // "file:line:col (main file)" -- the form every merge diagnostic prints
  // a definition sighting in.
  const auto sighting_loc = [&](const DefSighting& sighting) {
    return sighting.loc + " (" + tu_files_[sighting.tu] + ")";
  };
  for (const auto& [key, sightings] : defs_) {
    for (size_t i = 1; i < sightings.size(); ++i) {
      const DefSighting& first = sightings.front();
      const DefSighting& other = sightings[i];
      if (first.Level() != other.Level() ||
          first.target.value_or(default_target_) !=
              other.target.value_or(default_target_) ||
          first.readable_name != other.readable_name ||
          first.signature != other.signature) {
        Fail("task '" + first.name +
             "' is defined differently in two "
             "translation units: " +
             sighting_loc(other) + " and " + sighting_loc(first) +
             "; a task sighted in several translation "
             "units must be identical in each");
        return false;
      }
      if (first.invokes != other.invokes) {
        Fail("task '" + first.name +
             "' builds a different task graph in two "
             "translation units: " +
             sighting_loc(other) + " invokes " + invoke_list(other.invokes) +
             " but " + sighting_loc(first) + " invokes " +
             invoke_list(first.invokes) +
             "; each invoke must agree on its callee, mode, lane count, "
             "name and port bindings, including FIFO counts and depths");
        return false;
      }
    }
  }

  // Rules 4 and 5. Internal definitions cannot be tasks. The top must
  // resolve to one external function, and ordinary tasks need unique names.
  const DefSighting* template_top = nullptr;
  std::map<std::string, std::vector<const DefSighting*>> by_plain_name;
  for (const auto& [key, sightings] : defs_) {
    const auto& def = sightings.front();
    if (def.internal) {
      if (!def.task_shaped) continue;
      Fail("'" + def.fqn + "' at " + def.loc +
           " builds a tapa::task() but is not an externally linked global "
           "function (static, anonymous namespace, or a member function), "
           "so it can never be a task; give it external linkage");
      return false;
    }
    if (def.is_spec || def.pattern) {
      if (def.plain_name == top_ && !template_top) template_top = &def;
    } else {
      by_plain_name[def.plain_name].push_back(&def);
    }
  }
  const auto& top_candidates = by_plain_name[top_];
  if (top_candidates.empty() && template_top) {
    Fail("top-level task '" + top_ + "' (defined at " + template_top->loc +
         ") is a template; the top must be an ordinary function");
    return false;
  }
  if (top_candidates.empty()) {
    Fail("top-level task '" + top_ +
         "' not found (scanned translation "
         "units: " +
         ScannedTus() + ")");
    return false;
  }
  if (top_candidates.size() > 1) {
    Fail("top-level task '" + top_ +
         "' has multiple definitions: " + sighting_loc(*top_candidates[0]) +
         " and " + sighting_loc(*top_candidates[1]));
    return false;
  }
  const DefSighting& top = *top_candidates[0];
  const auto& top_key = top.key;
  if (top.target == SynthTarget::kIgnore) {
    Fail("tapa top-level task function cannot be ignored (defined at " +
         top.loc + ")");
    return false;
  }
  // An AI Engine top is the default for the tasks it invokes; the top
  // itself is the PL kernel unless it needs none (see PropagateAie). A leaf
  // top has nothing to hand the default to, and the PL kernel owns the
  // control interface.
  const bool aie_top =
      top.target.value_or(default_target_) == SynthTarget::kAie;
  if (aie_top && top.Level() != TaskLevel::kUpper) {
    Fail("top-level task '" + top_ + "' (defined at " + top.loc +
         ") is a leaf and cannot run on the AI Engine: the PL kernel owns the "
         "control interface, so invoke the AI Engine work from an upper top");
    return false;
  }

  // Discovery: breadth-first over the merged invoke edges.
  std::queue<const DefSighting*> work;
  auto discover = [&](const DefSighting& sighting, const DefSighting* invoker) {
    auto [it, inserted] = tasks_.try_emplace(sighting.key);
    if (!inserted) return;
    MergedTask& task = it->second;
    task.source = &sighting;
    if (sighting.is_spec) task.invoker = invoker;
    task.model.parameters = sighting.parameters;
    task.model.is_template_spec = sighting.is_spec;
    task.model.name = sighting.name;
    task.model.readable_name = sighting.readable_name;
    task.model.level = sighting.Level();
    task.model.target = sighting.target.value_or(default_target_);
    work.push(&sighting);
  };
  discover(top, nullptr);
  if (aie_top) tasks_.at(top_key).model.target = default_target_;
  while (!work.empty()) {
    const auto& caller = *work.front();
    work.pop();
    uint64_t positions = 0;
    for (const auto& edge : caller.invokes) {
      auto found = defs_.find(edge.callee_key);
      // Rule 1: every invoke must resolve to a definition somewhere.
      if (found == defs_.end()) {
        std::string message =
            "task '" + edge.callee_name + "' is invoked by '" +
            caller.plain_name + "' at " + edge.loc +
            " but has no definition in any scanned translation unit (" +
            ScannedTus() + ")";
        for (const auto& [key2, sightings] : defs_) {
          if (sightings.front().fqn == edge.callee_fqn) {
            message +=
                "; a function with the same name but a different "
                "signature is defined at " +
                sighting_loc(sightings.front());
            break;
          }
        }
        Fail(std::move(message));
        return false;
      }
      // Rule 4 (invoked half).
      const DefSighting& callee = found->second.front();
      if (callee.internal) {
        Fail("task '" + callee.name + "' invoked by '" + caller.plain_name +
             "' at " + edge.loc +
             " is not an externally linked free function (static, "
             "anonymous namespace, or a member function); tasks must be");
        return false;
      }
      // The chain shares one position space across callees. Check it
      // before expanding any replicas into instances in the second pass.
      positions += InvokeCount(edge.args.repeat);
      if (positions > (uint64_t{1} << 32)) {
        Fail("task '" + caller.name + "' needs " + std::to_string(positions) +
             " child instances after invoking '" + callee.name + "' at " +
             edge.loc +
             "; zero-based invocation positions must fit in 32 bits");
        return false;
      }
      discover(callee, &caller);
    }
  }
  // A mapping must name a task of this graph: one naming a helper or a
  // task the top never reaches would otherwise be ignored, typo or not.
  for (const auto& mapping : task_targets_) {
    const std::string& name = mapping.first;
    const bool reached = std::any_of(
        tasks_.begin(), tasks_.end(),
        [&](const auto& entry) { return entry.second.source->Matches(name); });
    if (!reached) {
      Fail("--target maps '" + name +
           "', but no task of that name runs "
           "under the top-level task '" +
           top_ + "'");
      return false;
    }
  }
  if (!ResolveHierarchy(top_key, aie_top)) return false;

  // Vitis HLS renames a top function whose name begins with '_' (`_Fill`
  // becomes module `p_Fill`), so the task's RTL and reports never appear
  // under its name; mangled task names carry a prefix for the same reason.
  for (const auto& [key, task] : tasks_) {
    const TaskModel& model = task.model;
    if (model.name.empty() || model.name.front() != '_' ||
        model.target == SynthTarget::kAie ||
        model.target == SynthTarget::kIgnore) {
      continue;
    }
    Fail("task '" + model.name + "' (defined at " + task.source->loc +
         ") begins with '_': Vitis HLS renames such a module (to 'p_...'), so "
         "its RTL would never appear under the task's name; rename the task");
    return false;
  }

  // Rule 2, site half: the mirror writes one file per source path, so a
  // task sighted at two distinct sites would need two different rewrites of
  // the same task. A header task sighted by several TUs sits at one site
  // and dedupes; an implicit specialization is sighted at its point of
  // instantiation, which is per-TU by construction and carries no second
  // definition.
  for (const auto& [key, task] : tasks_) {
    const auto& first = *task.source;
    for (const DefSighting& other : defs_.at(key)) {
      if (other.implicit_spec) continue;
      if (other.site == first.site) continue;
      Fail("task '" + first.name + "' is defined at two locations: " +
           sighting_loc(first) + " and " + sighting_loc(other) +
           "; a task must be defined in exactly one place (a task defined "
           "in a header shared by several translation units is one "
           "definition and merges silently)");
      return false;
    }
  }

  // A specialization goes by its mangled name. A plain task and a
  // specialization may therefore share a name, but never a guard.
  std::vector<std::string> task_keys;
  task_keys.reserve(tasks_.size());
  for (auto& [key, task] : tasks_) {
    const auto& name = task.source->plain_name;
    const auto it = by_plain_name.find(name);
    if (it != by_plain_name.end() && it->second.size() > 1) {
      const auto& defs = it->second;
      Fail("task '" + name + "' re-defined: " + sighting_loc(*defs[1]) +
           " and " + sighting_loc(*defs[0]) +
           "; task names must be unique across the program");
      return false;
    }
    const auto& model = task.model;
    task_keys.push_back(model.name);
    by_name_.emplace(model.name, &task);
    // Which directions the body actually uses is known in pass 2. Reserve
    // both now so that the input file order cannot decide a collision.
    if (!model.IsAieKernel()) continue;
    for (unsigned i = 0; i < model.parameters.size(); ++i) {
      const auto& param = model.parameters[i];
      if (!IsAsyncMmap(param.kind)) continue;
      for (bool writes : {false, true})
        task.mover_names[{i, writes}] =
            generated(MoverName(model.name, param.name, writes));
    }
  }
  if (const std::optional<std::string> collision =
          TaskGuardCollision(task_keys)) {
    Fail(*collision);
    return false;
  }
  return true;
}

Program ProgramBuilder::TuView(clang::ASTContext& ctx,
                               const std::vector<IncludeDirective>& log) {
  FunctionNames names(ctx);
  return ViewFor(names, TreeFiles(ctx, log));
}

Program ProgramBuilder::ViewFor(FunctionNames& names,
                                const std::set<clang::FileID>& files) {
  auto& ctx = names.ctx;
  Program view;
  view.top = top_;
  view.file_funcs = CollectSourceFunctions(
      ctx, files, stream_closes_ ? &view.instantiated : nullptr);
  const auto visible = ScanFunctions(names, view.file_funcs);
  for (const auto& [key, func] : visible) {
    const auto def = defs_.find(key);
    if (def == defs_.end() || !def->second.front().task_shaped ||
        tasks_.count(key))
      continue;
    auto& model = view.definitions[func->getCanonicalDecl()].signature;
    model.def = func;
    model.level = TaskLevel::kUpper;
    model.parameters = def->second.front().parameters;
  }
  for (const auto& [key, task] : tasks_) {
    if (!task.source) continue;
    const auto& graph = task.model;
    // The AI Engine compiler sets this target macro for every kernel.
    // All Xilinx flows share one PL helper policy and therefore one
    // unconditional fallback, including generated movers and ring kernels.
    if (graph.target == SynthTarget::kIgnore) {
      view.helper_guards[graph.target].push_back(TaskGuardDefine(graph.name));
    } else {
      if (graph.target == SynthTarget::kAie)
        view.helper_guards.try_emplace(graph.target, 1, "TAPA_TARGET_AIE_");
      if (graph.target != SynthTarget::kAie || graph.HasPlKernelVariant())
        view.helper_guards.try_emplace(default_target_);
    }
    // An implicit specialization shares its source body with the primary,
    // even in a TU that never instantiates it. An explicit specialization
    // owns its body and its declarations.
    const auto pattern = task.source->primary_key.empty()
                             ? visible.end()
                             : visible.find(task.source->primary_key);
    const auto* def = pattern == visible.end() ? nullptr : pattern->second;
    if (auto visible_it = visible.find(key); visible_it != visible.end()) {
      def = visible_it->second;
      // Only the definition needs the payload layout. Wherever visible,
      // it must agree with the width shared by the graph and all shells.
      for (const auto* param : def->parameters()) {
        const auto& formal = graph.Parameter(param);
        if (!formal.stream_width) continue;
        const auto bits = StreamElementWidth(param);
        if (!bits && names.main_file != tu_files_[task.source->tu]) continue;
        if (bits != formal.stream_width)
          ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                           param->getLocation(),
                           "stream parameter '%0' of task '%1' has width %2 "
                           "bits, but its definition at %3 has width %4 bits")
              << formal.name << graph.name << std::to_string(bits)
              << task.source->loc << std::to_string(formal.stream_width);
      }
    }
    if (def == nullptr) continue;
    TaskModel model;
    model.def = def;
    model.is_template_spec = graph.is_template_spec;
    model.name = graph.name;
    model.readable_name = graph.readable_name;
    model.level = graph.level;
    model.target = graph.target;
    model.parameters = graph.parameters;
    if (graph.is_template_spec) {
      if (graph.IsAieKernel() && task.source->primary_key.empty() &&
          std::any_of(graph.parameters.begin(), graph.parameters.end(),
                      [](const auto& p) { return p.frame.has_value(); })) {
        // A framed explicit specialization becomes its own concrete entry.
        // Keep its namespace so unqualified names in the body still resolve.
        if (const auto* ns = llvm::dyn_cast<clang::NamespaceDecl>(
                def->getDeclContext()->getRedeclContext()))
          model.aie_entry = ns->getQualifiedNameAsString() + "::";
        model.aie_entry += model.name;
      }
      const auto* written = pattern == visible.end() ? def : pattern->second;
      auto& [signature, guards] = view.definitions[written->getCanonicalDecl()];
      if (guards.empty()) {
        signature = model;
        signature.def = written;
        // Bind the pattern once to the names and unexpanded packs in
        // this TU. Only its wrapper uses the concrete parameter list.
        if (pattern != visible.end()) {
          signature.parameters = TaskParameters(written);
          for (unsigned i = 0; i < signature.parameters.size(); ++i) {
            const auto frame = frame_sizes_.find({pattern->first, i});
            if (frame != frame_sizes_.end())
              signature.parameters[i].frame = frame->second.value;
          }
        }
      } else if (std::tie(model.target, model.name) <
                 std::tie(signature.target, signature.name)) {
        // Diagnostics use the first backend's first task.
        signature.target = model.target;
        signature.name = model.name;
        signature.readable_name = model.readable_name;
      }
      // A collision can give a specialization a name unlike its key.
      auto& group = guards[model.target];
      const auto guard = TaskGuardDefine(model.name);
      group.insert(std::lower_bound(group.begin(), group.end(), guard), guard);
    }
    // The mangled wrapper is spliced after its invoker's definition; a TU
    // holding only the invoker's declaration must not splice anything into
    // it, or the header holding that declaration would render differently
    // than in the TU that owns the definition.
    if (task.invoker && model.aie_entry.empty()) {
      if (auto invoker_it = visible.find(task.invoker->key);
          invoker_it != visible.end() &&
          invoker_it->second->isThisDeclarationADefinition()) {
        model.invoker = invoker_it->second;
      }
    }
    view.tasks.emplace(model.name, std::move(model));
  }
  return view;
}

bool ProgramBuilder::FillOwnedTasks(int tu, Program& view,
                                    FunctionNames& names) {
  auto& ctx = names.ctx;
  std::map<const clang::FunctionDecl*, TaskModel*> leaves;
  for (auto& [key, task] : tasks_) {
    if (!task.source || task.source->tu != tu) continue;
    // The rewriter needs just the signature and its live AST bindings.
    // Keep that small view separate from the graph being built here.
    const auto it = view.tasks.find(task.model.name);
    const auto* local = it == view.tasks.end() ? nullptr : it->second.def;
    // A declaration or a template pattern suffices to guard a shared
    // header. The owner needs the concrete definition it indexed.
    if (!local || !local->isThisDeclarationADefinition() ||
        local->isFunctionTemplateSpecialization() !=
            task.model.is_template_spec) {
      ReportCustomDiag(
          ctx, clang::DiagnosticsEngine::Error, {},
          "task '%0' lost its definition at %1 between compiler passes")
          << task.model.name << task.source->loc;
      return false;
    }
    TaskModel model = it->second;
    model.ports = BuildPorts(ctx, model);
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) return false;
    if (model.target == SynthTarget::kAie) {
      FillAieTask(task, model, view);
    } else if (stream_closes_ && model.level == TaskLevel::kLower &&
               model.target != SynthTarget::kIgnore) {
      leaves.emplace(model.def, &task.model);
    }
    // An ignored task's body is only its software model, free to invoke.
    if (model.target != SynthTarget::kIgnore) {
      const auto& edges = task.source->invokes;
      size_t next = 0;
      const auto resolve =
          [&, active = !task.calls.empty()](
              const clang::FunctionDecl* callee,
              const InvokeArguments& args) -> std::optional<InvokeTarget> {
        if (next == edges.size()) return std::nullopt;
        const auto& edge = edges[next++];
        if (edge.callee_key != names.Get(callee).key ||
            edge.args.arity != args.arity ||
            edge.args.invalid_name != args.invalid_name || !(edge.args == args))
          return std::nullopt;
        const auto& child = tasks_.at(edge.callee_key);
        const auto& def = child.model;
        return InvokeTarget{def, active && child.source->returns &&
                                     def.level == TaskLevel::kLower &&
                                     def.target != SynthTarget::kAie &&
                                     def.target != SynthTarget::kIgnore};
      };
      const bool complete =
          ParseTaskBody(ctx, model, model.name == top_, resolve);
      if ((!complete || next != edges.size()) &&
          !ctx.getDiagnostics().hasFatalErrorOccurred()) {
        ReportCustomDiag(
            ctx, clang::DiagnosticsEngine::Error, model.def->getLocation(),
            "task '%0' changed its invokes between compiler passes")
            << model.name;
        return false;
      }
    }
    // The graph outlives this translation unit.
    model.def = nullptr;
    model.invoker = nullptr;
    for (auto& [name, stream] : model.streams) stream.decl = nullptr;
    task.model = std::move(model);
    if (ctx.getDiagnostics().hasFatalErrorOccurred()) return false;
  }
  if (stream_closes_) stream_closes_->Collect(ctx, view, leaves);
  return true;
}

void ProgramBuilder::FillAieTask(const MergedTask& task, TaskModel& model,
                                 Program& view) const {
  for (const auto& [i, use] : AnalyzeAieTask(model)) {
    Port* port = FindPort(model, model.parameters.at(i).name);
    if (!port) continue;
    for (const bool writes : {false, true}) {
      if (!(writes ? use.writes : use.reads)) continue;
      TaskModel mover;
      mover.name = task.mover_names.at({i, writes});
      mover.readable_name = mover.name;
      mover.target = default_target_;
      mover.ports = MoverPorts(*port, writes, use.responses);
      (writes ? port->aie_writes : port->aie_reads) = mover.name;
      view.movers.push_back({std::move(mover), writes, model.def});
    }
  }
}

void ProgramBuilder::RewriteTreeTu(
    clang::ASTContext& ctx, std::vector<IncludeDirective> log,
    const clang::syntax::TokenBuffer* tokens,
    const std::vector<clang::SourceRange>& skipped,
    const std::vector<ExpansionPragma>& pragmas) {
  FunctionNames names(ctx);
  const int tu = TuOf(names.main_file);
  TreeSession session(ctx, log, tree_writer_->main_files(), tokens, pragmas);
  Program view = ViewFor(names, session.FileIds());
  if (!FillOwnedTasks(tu, view, names)) return;

  const XilinxBackend hls(/*is_vitis=*/false);
  const XilinxBackend vitis(/*is_vitis=*/true);
  const IgnoreBackend ignore;
  const AieBackend aie;
  RewriteTreeFiles(view, default_target_, Backends{hls, vitis, ignore, aie},
                   ctx, session, skipped);
  // The emitted signatures and the graph use the same ordered ports.
  for (auto& mover : view.movers) {
    auto& generated = tasks_[mover.task.name];
    generated.model = std::move(mover.task);
    by_name_.emplace(generated.model.name, &generated);
  }
  session.FlushMacroSplices();

  std::string error;
  if (!tree_writer_->AddTu(ctx, std::move(log), session, &error)) {
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                     ctx.getSourceManager().getLocForStartOfFile(
                         ctx.getSourceManager().getMainFileID()),
                     "rewritten-tree emission failed: %0")
        << error;
    return;
  }
  for (const auto& [path, buffer] : session.buffers()) {
    (void)buffer;
    ReportLeakedAttrs(tree_writer_->Rendered(path), path, ctx, reported_leaks_);
  }
}

bool ProgramBuilder::CheckAieEot() {
  // A PL task that closes a stream feeding an AI Engine task would put an
  // end-of-transmission token on it; the AI Engine reads that as data.
  if (!stream_closes_) return true;
  stream_closes_->Resolve();
  // The invoke bindings already select an exact instance and array lane
  // for each end. Propagate reads and closes over those bindings once.
  struct PortUse {
    const std::string* closed = nullptr;
    const TaskModel* reader = nullptr;
  };
  using Uses = std::map<std::string, PortUse>;
  std::map<const TaskModel*, Uses> uses;
  for (const auto* upper : uppers_) {
    auto& ports = uses[upper];
    for (const auto& [name, instances] : upper->instances) {
      const auto* child = FindTask(name);
      if (!child) continue;
      auto& inner = uses[child];
      for (const auto& instance : instances) {
        for (const auto& [formal, arg] : instance.args) {
          if (!IsStreamInterface(arg.cat)) continue;
          auto& outer = ports[arg.arg];
          if (IsInputStream(arg.cat)) {
            // An upper target is only a default. Follow the actual reader.
            outer.reader = child->IsAieKernel() ? child : inner[formal].reader;
          } else if (inner[formal].closed ||
                     child->closed_ports.count(formal) ||
                     child->closed_ports.count(ArrayBaseName(formal))) {
            outer.closed = &formal;
          }
        }
      }
    }
  }
  for (const auto& [key, task] : tasks_) {
    const TaskModel& upper = task.model;
    auto& ports = uses[&upper];
    for (const auto& [fifo, stream] : upper.streams) {
      if (!stream.produced_by || !stream.consumed_by) continue;
      const auto [closed, reader] = ports[fifo];
      if (!closed || !reader) continue;
      Fail("task '" + stream.produced_by->task + "' closes its stream '" +
           *closed + "', which feeds the AI Engine task '" + reader->name +
           "' through '" + fifo + "' in '" + upper.name +
           "'; AI Engine streams carry no end-of-transmission token, so "
           "send an element count instead of closing the stream");
      return false;
    }
  }
  return true;
}

const TaskModel* ProgramBuilder::FindTask(const std::string& name) const {
  const auto it = by_name_.find(name);
  return it == by_name_.end() ? nullptr : &it->second->model;
}

bool ProgramBuilder::WriteTree(std::string* error) {
  return tree_writer_->Write(error);
}

using nlohmann::json;

// Let the serializer handle nested maps and arrays, including empty
// groups. Only the element types know the task graph's wire fields.
static void to_json(json& j, const Port& port) {
  j = {{kFieldCat, TapaKindCat(port.kind)},
       {kFieldName, port.name},
       {kFieldType, port.ctype},
       {kFieldWidth, port.width}};
  if (port.chan_count) j[kFieldChanCount] = *port.chan_count;
  if (port.chan_size) j[kFieldChanSize] = *port.chan_size;
  if (port.frame) j[kFieldFrame] = *port.frame;
  if (port.ring) j[kFieldRing] = *port.ring;
  if (port.aie_reads) j[kFieldAieMovers][kFieldReads] = *port.aie_reads;
  if (port.aie_writes) j[kFieldAieMovers][kFieldWrites] = *port.aie_writes;
}

static void to_json(json& j, const Arg& arg) {
  j[kFieldCat] = TapaKindCat(arg.cat);
  // The RTL backend chooses the Verilog spelling of a constant.
  if (arg.value)
    j[kFieldArg] = {{kFieldWidth, arg.width}, {kFieldValue, *arg.value}};
  else
    j[kFieldArg] = arg.arg;
}

static void to_json(json& j, const Instance& inst) {
  j[kFieldStep] = inst.step;
  j[kFieldPosition] = inst.position;
  if (inst.name) j[kFieldName] = *inst.name;
  j[kFieldArgs] = inst.args;
}

static void to_json(json& j, const StreamDecl& stream) {
  // An absent depth identifies an external FIFO on the kernel boundary.
  if (stream.depth) j[kFieldDepth] = *stream.depth;
  if (stream.produced_by)
    j[kFieldProducedBy] = {stream.produced_by->task, stream.produced_by->index};
  if (stream.consumed_by)
    j[kFieldConsumedBy] = {stream.consumed_by->task, stream.consumed_by->index};
}

json ProgramBuilder::EmitJson() const {
  json tree_srcs = json::array();
  for (const std::string& src : tree_writer_->main_files()) {
    tree_srcs.push_back(tree_writer_->MainFileKey(src));
  }
  auto dirs = tree_writer_->ExternalBuckets();
  dirs.insert(dirs.begin(), "");
  const json tree_include_dirs = dirs;

  json out;
  out[kFieldSchemaVersion] = kSchemaVersion;
  out[kFieldTop] = top_;
  out[kFieldTarget] = FlowStr(default_target_);
  auto& tasks = out[kFieldTasks] = json::object();
  for (const auto& [name, task] : by_name_) {
    const TaskModel& model = task->model;
    auto& t = tasks[name];
    // HLS builds the whole tree. An AI Engine kernel includes just the TU
    // that provides its entry point. An implicit instantiation uses its
    // invoker's template wrapper. An explicit specialization owns its body.
    if (model.IsAieKernel()) {
      const auto* owner =
          task->source->primary_key.empty() ? task->source : task->invoker;
      const auto& file = tu_files_.at(owner->tu);
      t[kFieldSrcs] =
          json::array({tree_writer_->MainFileKey(CanonicalPath(file))});
    } else {
      t[kFieldSrcs] = tree_srcs;
    }
    t[kFieldIncludeDirs] = tree_include_dirs;
    t[kFieldDefines] = json::array({TaskGuardDefine(model.name)});
    if (model.HasPlKernelVariant()) {
      t[kFieldPlKernelDefines] = json::array({PlKernelGuardDefine(model.name)});
    }
    t[kFieldLevel] = LevelStr(model.level);
    t[kFieldSynth] = SynthStr(model.target);
    t[kFieldReadableName] = model.readable_name;
    if (!model.aie_entry.empty()) t[kFieldAieEntry] = model.aie_entry;
    t[kFieldPorts] = model.ports;
    if (model.aie_stack_bytes > 0) {
      t[kFieldAieStackBytes] = model.aie_stack_bytes;
    }
    if (model.level == TaskLevel::kUpper) {
      t[kFieldTasks] = model.instances;
      t[kFieldFifos] = model.streams;
    }
  }
  return out;
}

}  // namespace tapa::cc
