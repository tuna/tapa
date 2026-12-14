#ifndef TAPA_FRONTEND_PROGRAM_BUILDER_H_
#define TAPA_FRONTEND_PROGRAM_BUILDER_H_

#include <cstdint>
#include <deque>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Tooling/Syntax/Tokens.h"

#include "nlohmann/json.hpp"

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
// after both passes, EmitJson prints the single graph tapa-ir consumes.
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

  // After pass 2: rejects a PL task that closes a stream feeding an AI
  // Engine task. Returns false (and fills `errors()`) on a violation.
  bool CheckAieEot();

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

  // Materializes the guarded mirror accumulated by RewriteTreeTu.
  bool WriteTree(std::string* error);

  // The single merged task graph, in the stable field order and spelling.
  nlohmann::json EmitJson() const;

  // Merge-rule violations, one entry per failed rule check. The owner of
  // this class prints them; the builder itself stays silent so tests can
  // assert on the exact messages.
  const std::vector<std::string>& errors() const { return errors_; }

 private:
  // A call in an upper definition, in invoke order. The callee may be
  // defined in another translation unit.
  struct InvokeEdge {
    std::string callee_key;
    std::string callee_fqn;
    std::string callee_name;
    std::string loc;
    InvokeArguments args;

    bool operator==(const InvokeEdge& other) const {
      return callee_key == other.callee_key && args == other.args;
    }
  };

  struct MergedTask;
  struct TranslationUnit {
    std::string file;
    std::vector<MergedTask*> owned;
  };

  // One function definition sighted in one TU, as pure data: AST pointers
  // are dropped at the end of IndexTu, so the merge never touches dead state.
  struct DefSighting {
    // The canonical function identity from FunctionNames. Only external
    // free functions can be tasks and share a key across TUs.
    std::string key;
    // The definition's canonical path + file offset, the site identity: one
    // key sighted at two distinct sites is one function defined twice,
    // which a single mirrored tree cannot honor.
    std::string site;
    std::vector<InvokeEdge> invokes;
    std::string branch;  // Location of a conditional invoke, if any.
    // For a template specialization: the identity key of its primary
    // template pattern, so a TU that never instantiates the task can still
    // find (and identically guard) the shared header that defines the
    // pattern.
    std::string primary_key;
    // The parameter in the primary that each concrete parameter expands.
    std::vector<unsigned> primary_params;
    std::string name;        // graph key: plain name, mangled for specs
    std::string plain_name;  // unqualified name
    std::string readable_name;
    std::string fqn;
    // Scope of a wrapper after this upper, or of a concrete leaf body.
    std::string entry_scope;
    std::string signature;  // specialization only, otherwise in key
    std::vector<Port> ports;
    std::string loc;  // rendered file:line:col of the definition
    TranslationUnit* tu = nullptr;
    bool is_spec = false;
    bool implicit_spec = false;  // an implicit instantiation, only sighted
                                 // through the invoke that triggered it
    bool pattern = false;        // a template pattern, typed by its
                                 // parameters rather than concrete types
    bool task_shaped = false;    // the body builds a tapa::task
    bool returns = false;        // not task-shaped, and CanReturn
    bool internal = false;       // static / anonymous namespace / a method
    // Only a written target or a command-line mapping blocks inheritance.
    std::optional<SynthTarget> target;

    TaskLevel Level() const {
      return task_shaped && target != SynthTarget::Ignore ? TaskLevel::kUpper
                                                          : TaskLevel::kLower;
    }

    bool Matches(const std::string& task) const {
      return plain_name == task || name == task || readable_name == task;
    }
  };

  // One merged task: the sightings agreed on one definition (the first, in
  // TU order, owns the model), plus the graph data pass 2 computes there.
  struct MergedTask {
    // The index is complete before discovery, so its declarations stay
    // stable. Generated movers have no source declaration. A template
    // wrapper belongs to the declaration containing the selected invoke.
    const DefSighting* source = nullptr;
    const DefSighting* invoker = nullptr;
    const DefSighting* EntryOwner() const {
      return source->primary_key.empty() ? source : invoker;
    }
    // Only calls that issue instances from the top belong to the physical
    // hierarchy. The sightings still record every source invocation.
    struct Call {
      const InvokeEdge& edge;
      MergedTask& child;
    };
    std::vector<Call> calls;
    // Names reserved in parameter order, keyed by (position, writes).
    std::map<std::pair<unsigned, bool>, std::string> mover_names;
    TaskModel model;
  };

  void IndexAnnotations(const std::string& key,
                        const clang::FunctionDecl* func);

  // The facts of one definition, pure data with locations pre-rendered.
  DefSighting MakeFacts(FunctionNames& names, const clang::FunctionDecl* def,
                        const FunctionName& name, TranslationUnit& tu) const;

  // Both passes must see the same definition closure. Only the index
  // pass keeps facts after the AST has been released.
  using VisibleFunctions = std::map<std::string, SourceFunction>;
  VisibleFunctions ScanFunctions(FunctionNames& names,
                                 std::vector<const clang::FunctionDecl*> funcs,
                                 TranslationUnit* index_tu = nullptr);
  void BindGuards(const MergedTask& task);
  // Bind signatures only to declarations visible in this translation unit.
  void BindTasks(Program& view, FunctionNames& names,
                 const VisibleFunctions& visible);
  bool FillOwnedTasks(const TranslationUnit& tu, Program& view,
                      FunctionNames& names, const VisibleFunctions& visible);
  // Check the task and add one PL mover per memory direction in use.
  void FillAieTask(MergedTask& task, const clang::FunctionDecl* def,
                   Program& view);
  TranslationUnit& UnitFor(const std::string& file, bool index);
  void Fail(std::string message);
  bool ApplyTaskAnnotations();
  bool PropagateAie(MergedTask& top);
  bool ResolveHierarchy(const std::string& top_key);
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
  std::map<std::string, Annotation<SynthTarget>> targets_;
  using ParameterKey = std::pair<std::string, unsigned>;
  std::map<ParameterKey, Annotation<int>> frame_sizes_, ring_slots_;
  // key -> sightings, in TU order.
  std::map<std::string, std::vector<DefSighting>> defs_;
  // merged task key -> the task (discovered only).
  std::map<std::string, MergedTask> tasks_;
  // Stable nodes in tasks_, indexed by the name used in hardware.
  std::map<std::string, const MergedTask*> by_name_;
  // One selection for all shared headers. An empty define list is the
  // fallback backend, including movers and a top's PL variant.
  TargetGuards helper_guards_;
  struct Template {
    TaskSignature signature;
    TargetGuards guards;
  };
  std::map<std::string, Template> templates_;
  // Children before parents for frame and end-marker routing.
  std::vector<const TaskModel*> uppers_;
  std::unique_ptr<StreamCloses> stream_closes_;
  std::vector<std::string> errors_;
  std::map<std::string, SynthTarget> task_targets_;
  // Leaked-attribute spellings already reported this run ("file:name"), so a
  // shared header's leak is diagnosed once no matter how many TUs render it.
  std::set<std::string> reported_leaks_;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_BUILDER_H_
