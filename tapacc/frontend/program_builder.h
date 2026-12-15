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
#include "clang/AST/Mangle.h"
#include "llvm/ADT/STLExtras.h"

#include "build_program.h"
#include "discover.h"
#include "invoke_parser.h"
#include "program.h"

namespace tapa::cc {

struct IncludeDirective;
struct TokenRecording;
class EditSink;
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
//   pass 2  RewriteTreeTu    apply one guarded rewrite to the mirrored
//                            files from the declarations in this TU.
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

  // Pass 2. Apply one guarded rewrite while this TU's include log and
  // optional recording of expanded tokens and directives are alive.
  void RewriteTreeTu(clang::ASTContext& ctx,
                     const std::vector<IncludeDirective>& log,
                     const TokenRecording* recording = nullptr);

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
  // A call in an upper definition, in invoke order. The callee may be
  // defined in another translation unit.
  struct InvokeEdge {
    Function& callee;
    std::string loc;
    InvokeArguments args;

    bool operator==(const InvokeEdge& other) const {
      return &callee == &other.callee && args == other.args;
    }
  };

  struct TranslationUnit {
    std::string file;
    std::vector<Function*> owned;
  };

  // These are the facts that must agree across translation units.
  // Keep locations rendered and leave every AST behind at the end of IndexTu.
  struct Sighting : TaskModel {
    TranslationUnit* tu = nullptr;
    std::string loc;        // presumed file:line:col
    std::string site;       // canonical file and offset in the mirror
    std::string signature;  // specialization only, otherwise in key
    std::vector<InvokeEdge> invokes;
    bool implicit_spec = false;

    bool SameDefinition(const Sighting& other, bool ignored = false) const {
      return (ignored || level == other.level) &&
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
    explicit Function(const clang::FunctionDecl* decl);
    std::vector<Sighting> others;
    std::string_view key;          // Owned by functions_.
    const std::string plain_name;  // unqualified name
    const std::string fqn;
    std::string invalid_chain;  // first offending call context in any TU
    std::string entry_scope;    // namespace of wrapper or concrete body
    // A concrete parameter expands one parameter of the primary template.
    Function* primary = nullptr;
    std::vector<unsigned> primary_params;
    bool shared = false;
    bool hidden = false;
    bool pattern = false;
    bool selected = false;
    bool returns = false;
    const bool internal;
    // A target is either the flow default, explicitly selected here, or
    // inherited from the nearest AI Engine parent.
    const Function* target_owner = nullptr;
    void SetTarget(SynthTarget requested) {
      target = requested;
      target_owner = this;
    }

    // Implicit specializations share the primary's annotations and body.
    const Function* Written() const { return primary ? primary : this; }

    // Order annotation diagnostics by declaration key.
    bool operator<(const Function& other) const { return key < other.key; }

    bool Matches(const std::string& task) const {
      if (plain_name == task || name == task || readable_name == task)
        return true;
      // A spelling disagreement gets the merge diagnostic, even when
      // --task-target names the later spelling.
      for (const auto& other : others)
        if (other.readable_name == task) return true;
      return false;
    }

    // A wrapper follows the declaration containing the first selected invoke.
    const Function* invoker = nullptr;
    const Function* EntryOwner() const { return primary ? invoker : this; }
    // A shared template can be visible without its specialization.
    // Splice the concrete movers with the wrapper in that case.
    const Function& MoverOwner() const {
      return primary && primary->shared ? *invoker : *this;
    }
    // The physical hierarchy uses only calls issued from the top.
    // The same source edges also retain zero-count and dormant invokes.
    bool issues_calls = false;
    auto Calls() const {
      return llvm::make_filter_range(invokes, [this](const InvokeEdge& edge) {
        return issues_calls && edge.args.Count();
      });
    }
  };

  // One identity per canonical declaration for the lifetime of this AST.
  // Discovery and replay use the same lookup, including for a forward
  // reference.
  class TuIndex {
   public:
    TuIndex(ProgramBuilder& builder, clang::ASTContext& ctx,
            const std::set<clang::FileID>& files, bool index,
            CallCheck check = nullptr);

    struct LocalSignature {
      TaskSignature signature;
      const TargetGuards* guards = nullptr;
    };
    struct Binding : SourceFunction {
      // A single local signature serves the whole redeclaration chain
      // of a template body or an unselected upper task.
      std::unique_ptr<LocalSignature> local;
      Function* task = nullptr;
      size_t name_length = 0;  // Before the internal linkage suffix.
      bool IsOrdinaryTask() const {
        return task && task->selected && !task->is_template_spec;
      }
    };
    using Table = std::map<std::string, Binding, std::less<>>;
    Function* Lookup(const clang::FunctionDecl* func) {
      return Get(func).second.task;
    }
    Function& Bind(const clang::FunctionDecl* func);
    // Only the exact redeclaration chain of a bound task owns its edits.
    const Binding* Source(const clang::FunctionDecl* decl) const {
      const auto* canonical = decl->getCanonicalDecl();
      const auto& source = names_.at(canonical)->second;
      return source.decl->getCanonicalDecl() == canonical ? &source : nullptr;
    }
    const SourceFunction* Definition(const Function& fn) const {
      const auto it = visible.find(fn.key);
      return it != visible.end() && it->second.decl &&
                     it->second.decl->isThisDeclarationADefinition()
                 ? &it->second
                 : nullptr;
    }

    clang::ASTContext& ctx;
    TranslationUnit& unit;
    ReturnCache returns;
    Table visible;
    // Only written functions have their own spelling to rewrite.
    std::vector<const clang::FunctionDecl*> file_funcs, instantiated;
    // Ordinary tasks and the wrappers visible here, in hardware-name order.
    std::set<TaskDecl> ordinary, wrappers;
    // A shared header needs the same movers in declaration order.
    std::vector<PortDecl> mover_sites;

   private:
    using Symbol = Table::value_type;
    Symbol& Get(const clang::FunctionDecl* func);
    std::unique_ptr<clang::MangleContext> mangler_;
    ProgramBuilder& builder_;
    const bool index_;
    std::map<const clang::FunctionDecl*, Symbol*> names_;
  };

  static std::string CanonicalSignature(const clang::FunctionDecl* func);
  void IndexAnnotations(TuIndex& tu, const clang::FunctionDecl* func);
  void IndexDefinition(TuIndex& tu, const TuIndex::Binding& source,
                       std::vector<InvokeEdge> invokes);
  void BindGuards(const Function& task);
  // Bind signatures only to declarations visible in this translation unit.
  void BindTasks(TuIndex& tu);
  bool FillOwnedTasks(TuIndex& tu);
  void RewriteTreeFiles(const TuIndex& tu, EditSink& edits) const;
  void ReportLeakedAttrs(const std::string& file, clang::ASTContext& ctx);
  // Replay the owner's calls against the merged edges before binding lanes.
  bool ParseTaskBody(const SourceFunction& source, Function& task, TuIndex& tu);
  // Check the task and add one PL mover per memory direction in use.
  void FillAieTask(Function& task, const clang::FunctionDecl* def);
  TranslationUnit& UnitFor(const clang::ASTContext& ctx, bool index);
  bool Fail(std::string message);
  bool ApplyTaskAnnotations();
  bool CheckAieEot();
  std::string EmitJson() const;
  bool PropagateAie(Function& top);
  bool ResolveHierarchy(Function& top);
  std::string ScannedTus() const;

  std::string top_;
  FlowTarget flow_;
  std::unique_ptr<TreeWriter> tree_writer_;
  // A definition keeps its owner as more files are indexed.
  std::deque<TranslationUnit> units_;
  // Only ports renamed across declarations need a shared spelling.
  std::deque<Port::Prototype> prototypes_;

  // A declaration-only TU can carry an annotation for a task defined elsewhere.
  template <typename T>
  struct Annotation {
    T value;
    std::string loc;
  };
  std::map<const Function*, Annotation<SynthTarget>> targets_;
  using ParameterKey = std::pair<Function&, unsigned>;
  std::map<ParameterKey, Annotation<int>> frame_sizes_, ring_slots_;
  // Resolve forward calls in place. An invoked function with no definition
  // keeps a null TU until discovery diagnoses it on a reachable path.
  std::map<std::string, Function, std::less<>> functions_;
  // Discovery and declaration order are views of the same stable nodes.
  // Only generated movers have no declaration.
  std::vector<std::reference_wrapper<Function>> tasks_;
  std::deque<AieMemory> memories_;
  // A null entry TU builds the whole tree.
  struct Entry {
    const TaskModel& model;
    const TranslationUnit* tu = nullptr;
  };
  std::map<std::string_view, Entry> by_name_;
  // One selection for all shared headers. An empty define list is the
  // fallback backend, including movers and a top's PL variant.
  TargetGuards helper_guards_;
  struct Template {
    const TaskSignature* signature = nullptr;
    TargetGuards guards;
  };
  std::map<const Function*, Template> templates_;
  // Children before parents for frame and end-marker routing.
  std::vector<TaskBody*> uppers_;
  class StreamCloses;
  std::unique_ptr<StreamCloses> stream_closes_;
  std::vector<std::string> errors_;
  std::map<std::string, SynthTarget> task_targets_;
  // Leaked-attribute spellings already reported this run ("file:name"), so a
  // shared header's leak is diagnosed once no matter how many TUs render it.
  std::set<std::string> reported_leaks_;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PROGRAM_BUILDER_H_
