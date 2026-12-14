#ifndef TAPA_FRONTEND_PROGRAM_BUILDER_H_
#define TAPA_FRONTEND_PROGRAM_BUILDER_H_

#include <cstdint>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Tooling/Syntax/Tokens.h"

#include "build_program.h"
#include "discover.h"
#include "invoke_parser.h"
#include "program.h"

namespace tapa::cc {

struct ExpansionPragma;
struct FunctionName;
class FunctionNames;
struct IncludeDirective;
class StreamCloses;
class TreeWriter;

// Builds one merged task graph out of any number of translation units, in two
// passes over the same file list (each ClangTool action owns its ASTContext,
// so AST nodes never survive their TU):
//
//   pass 1  IndexTu          collect definitions and invoke edges from every
//                            mirrored user file of the TU; no rewriting, no
//                            JSON.
//   merge   MergeAndDiscover build the merged definition index, BFS from the
//                            top over the merged invoke edges, and check the
//                            merge rules below; pure data, no AST.
//   pass 2  RewriteTreeTu    build a per-TU Program view and apply one
//                            guarded rewrite across the mirrored files.
//
// After both passes, Emit validates the graph and writes the mirror.
//
// Merge rules (each with a diagnostic collected into `errors()`):
//   1. a task defined in one TU and invoked from another takes its ports,
//      instances, streams, and rewritten text from the owning TU; an invoke
//      whose callee has no definition anywhere is an error naming the invoke
//      site and the scanned TUs (plus the location of a same-name definition
//      with a different signature, the decl/def mismatch case);
//   2. a header-defined task dedupes by its identity key (FQN + canonical
//      signature, so a TU that invokes through a bare declaration matches
//      the TU that owns the definition); divergent sightings are an error
//      printing both definitions, and a task defined at two distinct sites
//      is an error printing both locations -- one mirror serves every TU,
//      so a task must be defined in exactly one place. The sightings must
//      agree on the graph of a shared upper definition, including each
//      invoke's callee, mode, repetition, name and port bindings.
//      The rewritten upper body is a shell, so identical bytes cannot
//      establish this;
//   3. template specializations merge by mangled key; distinct
//      instantiations are distinct tasks;
//   4. an internal-linkage task (`static`, anonymous namespace) is a hard
//      error whether it is task-shaped or referenced by an invoke;
//   5. the top must resolve to exactly one merged definition; "top not
//      found" lists every TU scanned.
struct TreeConfig {
  std::string out_root;
  std::vector<std::string> main_files;
};

class ProgramBuilder {
 public:
  ProgramBuilder(std::string top, FlowTarget flow, TreeConfig tree);
  ~ProgramBuilder();
  ProgramBuilder(ProgramBuilder&&) noexcept;
  ProgramBuilder& operator=(ProgramBuilder&&) noexcept;

  // Pass 1. Registers the TU (by main-file path, in first-seen order) and
  // folds its sightings and invoke edges into the shared index. `log` is
  // the TU's recorded include directives: they decide which files are user
  // code and therefore indexed and mirrored.
  void IndexTu(clang::ASTContext& ctx, const std::vector<IncludeDirective>& log,
               CallCheck check = nullptr);

  // Per-task target mappings (`--task-target NAME:T`), applied over the
  // sightings' attributes at the start of MergeAndDiscover.
  void SetTaskTargets(std::map<std::string, SynthTarget> targets);

  // Merge + discovery. Returns false (and fills `errors()`) on a violated
  // merge rule; the caller must not run pass 2 afterwards. It also puts
  // the subtree of every AI Engine upper task on the AI Engine.
  bool MergeAndDiscover();

  // Pass 2: apply one guarded rewrite across the mirror and absorb the TU
  // while its SourceManager-bound include log is alive. `tokens` is the
  // TU's recorded expanded-token stream (null when this run recorded none);
  // rewrite edits anchored inside macro expansions compose into its
  // invocation splices.
  // `skipped` lists the ranges the preprocessor skipped in this TU, and
  // `pragmas` the `_Pragma` operators its macro expansions carry, which a
  // splice must keep.
  void RewriteTreeTu(clang::ASTContext& ctx,
                     const std::vector<IncludeDirective>& log,
                     const clang::syntax::TokenBuffer* tokens,
                     const std::vector<clang::SourceRange>& skipped,
                     const std::vector<ExpansionPragma>& pragmas);

  // The merged model of a task by graph name (the JSON `tasks` key), or
  // nullptr. Ports/instances/streams are filled once the owning TU has gone
  // through RewriteTreeTu. The retained graph contains no AST pointers.
  const TaskModel* FindTask(const std::string& name) const;

  // Encode the graph before writing any files. Return it only when both
  // outputs succeeded. The caller reports errors() on failure.
  std::optional<std::string> Emit();

  const std::vector<std::string>& errors() const { return errors_; }

 private:
  struct Function;
  struct MergedTask;
  // A call in an upper definition, in invoke order. The callee may be
  // defined in another translation unit.
  struct InvokeEdge {
    Function& callee;
    std::string loc;
    InvokeArguments args;

    // Discovery resolves every edge from a selected definition.
    MergedTask& Child() const { return *callee.task; }

    bool operator==(const InvokeEdge& other) const {
      return &callee == &other.callee && args == other.args;
    }
  };

  struct TranslationUnit {
    std::string file;
    std::vector<MergedTask*> owned;
  };

  // These are the facts that must agree across translation units.
  // Keep locations rendered and leave every AST behind at the end of IndexTu.
  struct Sighting {
    TranslationUnit* tu = nullptr;
    std::string loc;   // presumed file:line:col
    std::string site;  // canonical file and offset in the mirror
    std::string readable_name;
    std::string signature;  // specialization only, otherwise in key
    std::vector<InvokeEdge> invokes;
    bool task_shaped = false;
    bool implicit_spec = false;

    bool SameDefinition(const Sighting& other, bool ignored = false) const {
      return (ignored || task_shaped == other.task_shaped) &&
             readable_name == other.readable_name &&
             signature == other.signature;
    }
    bool SameSite(const Sighting& other) const {
      return other.implicit_spec || site == other.site;
    }
    std::string Where() const { return loc + " (" + tu->file + ")"; }
  };

  // The first sighting owns the ports and body analysis. A shared
  // definition has one task name, target and template binding.
  struct Function : Sighting {
    explicit Function(const FunctionName& id);
    MergedTask* task = nullptr;
    std::vector<Sighting> others;
    const std::string key;
    std::string name;              // graph key: plain name, mangled for specs
    const std::string plain_name;  // unqualified name
    const std::string fqn;
    std::string branch;       // first conditional invoke in any TU
    std::string entry_scope;  // namespace of wrapper or concrete body
    std::vector<Port> ports;
    // A concrete parameter expands one parameter of the primary template.
    const Function* primary = nullptr;
    std::vector<unsigned> primary_params;
    bool is_spec = false;
    bool pattern = false;
    bool returns = false;
    const bool internal;
    // Only a written target or a command-line mapping blocks inheritance.
    std::optional<SynthTarget> target;

    // Implicit specializations share the primary's annotations and body.
    const Function* Written() const { return primary ? primary : this; }

    // Order annotation diagnostics by declaration key.
    bool operator<(const Function& other) const { return key < other.key; }

    TaskLevel Level() const {
      return task_shaped && target != SynthTarget::Ignore ? TaskLevel::kUpper
                                                          : TaskLevel::kLower;
    }

    bool Matches(const std::string& task) const {
      if (plain_name == task || name == task || readable_name == task)
        return true;
      // A spelling disagreement gets the merge diagnostic, even when
      // --task-target names the later spelling.
      for (const auto& other : others)
        if (other.readable_name == task) return true;
      return false;
    }
  };

  // One merged task: the sightings agreed on one definition (the first, in
  // TU order, owns the model), plus the graph data pass 2 computes there.
  struct MergedTask {
    // The index is complete before discovery, so its declarations stay
    // stable. Generated movers have no source declaration. A template
    // wrapper belongs to the declaration containing the selected invoke.
    const Function* source = nullptr;
    const Function* invoker = nullptr;
    const Function* EntryOwner() const {
      return source->primary ? invoker : source;
    }
    // Only calls that issue instances from the top belong to the physical
    // hierarchy. The sightings still record every source invocation.
    std::vector<const InvokeEdge*> calls;
    // Names reserved in parameter order, keyed by (position, writes).
    std::map<std::pair<unsigned, bool>, std::string> mover_names;
    TaskModel model;
  };

  void IndexAnnotations(const FunctionName& id,
                        const clang::FunctionDecl* func);

  Function& BindFunction(const FunctionName& name);
  void IndexDefinition(FunctionNames& names, const SourceFunction& source,
                       const FunctionName& name, TranslationUnit& tu,
                       ReturnCache& returns, std::vector<InvokeEdge> invokes);

  // Both passes must see the same definition closure. Only the index
  // pass keeps facts after the AST has been released.
  // FunctionNames owns the canonical key strings for this TU.
  using VisibleFunctions = std::map<std::string_view, SourceFunction>;
  VisibleFunctions ScanFunctions(FunctionNames& names,
                                 std::vector<const clang::FunctionDecl*> funcs,
                                 TranslationUnit* index_tu = nullptr);
  void BindGuards(const MergedTask& task);
  // Bind signatures only to declarations visible in this translation unit.
  bool BindTasks(Program& view, clang::ASTContext& ctx);
  bool FillOwnedTasks(const TranslationUnit& tu, Program& view,
                      FunctionNames& names, const VisibleFunctions& visible);
  // Replay the owner's calls against the merged edges before binding lanes.
  bool ParseTaskBody(const SourceFunction& source, MergedTask& task,
                     FunctionNames& names);
  // Check the task and add one PL mover per memory direction in use.
  void FillAieTask(MergedTask& task, const clang::FunctionDecl* def,
                   Program& view);
  TranslationUnit& UnitFor(const std::string& file, bool index);
  void Fail(std::string message);
  bool ApplyTaskAnnotations();
  bool CheckAieEot();
  std::string EmitJson() const;
  bool PropagateAie(MergedTask& top);
  bool ResolveHierarchy(const Function& top_source);
  std::string ScannedTus() const;

  std::string top_;
  FlowTarget flow_;
  std::unique_ptr<TreeWriter> tree_writer_;
  // A definition keeps its owner as more files are indexed.
  std::deque<TranslationUnit> units_;

  // A declaration-only TU can carry an annotation for a task defined elsewhere.
  template <typename T>
  struct Annotation {
    T value;
    std::string loc;
  };
  std::map<const Function*, Annotation<SynthTarget>> targets_;
  using ParameterKey = std::pair<const Function&, unsigned>;
  std::map<ParameterKey, Annotation<int>> frame_sizes_, ring_slots_;
  // Resolve forward calls in place. An invoked function with no definition
  // keeps a null TU until discovery diagnoses it on a reachable path.
  std::map<std::string, Function, std::less<>> functions_;
  // merged task key -> the task (discovered only).
  std::map<std::string, MergedTask> tasks_;
  // Stable nodes in tasks_, indexed by the name used in hardware.
  std::map<std::string, const MergedTask*> by_name_;
  // One selection for all shared headers. An empty define list is the
  // fallback backend, including movers and a top's PL variant.
  TargetGuards helper_guards_;
  struct Template {
    const TaskSignature* signature = nullptr;
    TargetGuards guards;
  };
  std::map<const Function*, Template> templates_;
  // Children before parents for frame and end-marker routing.
  std::vector<TaskModel*> uppers_;
  std::unique_ptr<StreamCloses> stream_closes_;
  std::vector<std::string> errors_;
  std::map<std::string, SynthTarget> task_targets_;
  // Leaked-attribute spellings already reported this run ("file:name"), so a
  // shared header's leak is diagnosed once no matter how many TUs render it.
  std::set<std::string> reported_leaks_;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_BUILDER_H_
