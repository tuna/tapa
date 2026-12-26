// API-level pins for macro_splice.h (selective macro expansion): the
// recorded token stream maps every edit anchored in an
// expansion to its OUTERMOST spelled invocation, edits compose into token
// slots deterministically, and rendering is a pure function of the recorded
// spellings. The production rewrite path over these APIs lives in
// macro_rewrite_test.cpp; this file pins the mechanics themselves.
//
// The embedded fixtures use the `tapa` raw-string delimiter, not `cpp`:
// clang-format maps C++ delimiters to the C++ language and reflows their
// content (joining a deliberately split macro invocation, for one), which
// the line-sensitive assertions cannot tolerate. No language is mapped to
// `tapa`, so the fixtures stay byte-stable under formatting.

#include <string>
#include <vector>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Expr.h"
#include "clang/AST/ExprCXX.h"
#include "clang/AST/Stmt.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/STLFunctionalExtras.h"
#include "llvm/Support/Casting.h"

#include "diag_capture.h"
#include "frontend/tapa_stub_decls.h"
#include "macro_splice.h"
#include "test_util.h"
#include "tree_writer.h"

namespace tapa::cc {
namespace {

// Each fixture puts the statement under test last in the named function.
// Check it before Clang releases the source manager and token recording.
using Check = llvm::function_ref<void(
    const clang::FunctionDecl&, const clang::Stmt&, const TokenRecording&)>;
bool RunRecorded(const std::string& code, const char* name, Check check,
                 const std::vector<std::string>& args = {"-std=c++17"}) {
  SourceRecorder* recorder = nullptr;
  bool visited = false;
  const bool parsed = test_support::RunClang(
      code, args, "input.cc", "expansion-splice-test", {},
      [&](clang::CompilerInstance& ci) {
        recorder =
            &SourceRecorder::Attach(ci.getPreprocessor(), SourcePass::kRewrite);
      },
      [&](clang::ASTContext& ctx) {
        const auto* task = ctx.getTranslationUnitDecl()
                               ->lookup(&ctx.Idents.get(name))
                               .find_first<clang::FunctionDecl>();
        ASSERT_NE(task, nullptr);
        const auto* body =
            llvm::dyn_cast_or_null<clang::CompoundStmt>(task->getBody());
        ASSERT_NE(body, nullptr);
        ASSERT_FALSE(body->body_empty());
        check(*task, *body->body_back(), *recorder->Consume());
        visited = true;
      });
  return parsed && visited;
}

std::string Spelling(const clang::FunctionDecl& task,
                     const ExpansionSplice& splice) {
  const auto& ctx = task.getASTContext();
  return clang::Lexer::getSourceText(splice.invocation(),
                                     ctx.getSourceManager(), ctx.getLangOpts())
      .str();
}

// The tapa-lib loop macro's shape: a for+if whose `if` is the region a
// `[[tapa::pipeline]]` pragma lowers into, nested inside a user macro the
// way FOR_EACH nests NOT_EOT.
using LoopCheck = llvm::function_ref<void(
    const clang::FunctionDecl&, const clang::ForStmt&, const TokenRecording&)>;
bool RunLoop(LoopCheck check, const std::string& before = {},
             const std::vector<std::string>& args = {"-std=c++17"}) {
  const std::string code = R"tapa(
#define NOT_EOT(fifo)                                                \
  for (bool valid_##fifo; !fifo.eot(valid_##fifo) || !valid_##fifo;) \
    if (valid_##fifo)
#define FOR_EACH(fifo) NOT_EOT(fifo)

struct Fifo {
  bool eot(bool& v) { return v, true; }
  int read() { return 0; }
  void flush() {}
};
)tapa" + before +
                           R"tapa(
void Task(Fifo& fifo) {
  FOR_EACH(fifo) { fifo.read(); }
}
)tapa";
  return RunRecorded(
      code, "Task",
      [&](const auto& task, const auto& stmt, const auto& recording) {
        const auto* loop = llvm::dyn_cast<clang::ForStmt>(&stmt);
        ASSERT_NE(loop, nullptr);
        ASSERT_TRUE(loop->getBeginLoc().isMacroID());
        check(task, *loop, recording);
      },
      args);
}

// What the FOR_EACH(fifo) invocation must render to, token by token.
constexpr char kForEachExpansion[] =
    "for ( bool valid_fifo ; ! fifo . eot ( valid_fifo ) || ! valid_fifo ; ) "
    "if ( valid_fifo )";

// A macro construct nested in a user macro resolves to the USER-level
// spelling, and the recorded expansion carries the whole for+if.
TEST(ExpansionSplice, OutermostInvocationOfNestedMacroIsTheUserOne) {
  const bool parsed =
      RunLoop([](const auto& task, const auto& loop, const auto& recording) {
        std::string why;
        auto splice = recording.SpliceFor(loop.getBeginLoc(), &why);
        ASSERT_TRUE(splice) << why;
        EXPECT_TRUE(splice->invocation().getBegin().isFileID());
        EXPECT_EQ(Spelling(task, *splice), "FOR_EACH(fifo)");
        EXPECT_EQ(splice->Render(), kForEachExpansion);
      });
  EXPECT_TRUE(parsed);
}

// The three edit shapes on token slots: an insert before a token, an
// insert after a token, and a replacement dropping a token range.
TEST(ExpansionSplice, TokenSlotEditsRenderDeterministically) {
  const bool parsed =
      RunLoop([](const auto&, const auto& loop, const auto& recording) {
        ASSERT_NE(loop.getBody(), nullptr);
        const auto body = loop.getBody()->getBeginLoc();
        std::string why;
        auto splice = recording.SpliceFor(body, &why);
        ASSERT_TRUE(splice) << why;
        ASSERT_TRUE(
            splice->Apply(SpliceEdit::kBefore, body, "_Pragma(\"one\")", &why))
            << why;
        ASSERT_TRUE(splice->Apply(SpliceEdit::kAfter, body, "/*after*/", &why))
            << why;
        const auto condition = loop.getCond()->getSourceRange();
        ASSERT_TRUE(splice->Apply(SpliceEdit::kReplace, condition, "c", &why))
            << why;
        EXPECT_EQ(splice->Render(),
                  "for ( bool valid_fifo ; c ; ) "
                  "_Pragma(\"one\") if /*after*/ ( valid_fifo )")
            << "slot edits compose in arrival order";
      });
  EXPECT_TRUE(parsed);
}

// Two replacements claiming one token have no single honest rendering;
// the second is rejected with a reason, and an insert at the same slot
// still composes.
TEST(ExpansionSplice, OverlappingReplacementsAreRejected) {
  CollectingDiagConsumer diags;
  RunLoop([&](const auto& task, const auto& loop, const auto& recording) {
    auto& ctx = task.getASTContext();
    ctx.getDiagnostics().setClient(&diags, /*ShouldOwnClient=*/false);
    EditSink edits(ctx, MirrorFiles(ctx, {}, {}), &recording);
    edits.Describe("loop condition");
    const auto* cond = loop.getCond();
    EXPECT_FALSE(edits.ReplaceText(cond->getSourceRange(), "a"));
    EXPECT_TRUE(edits.ReplaceText(cond->getSourceRange(), "b"));
    // A narrower replacement inside already-dropped tokens also conflicts.
    const auto* call = *cond->child_begin();
    EXPECT_TRUE(edits.ReplaceText(call->getSourceRange(), "c"));
    EXPECT_FALSE(edits.InsertTextBefore(loop.getBody()->getBeginLoc(),
                                        "_Pragma(\"x\")"));
  });
  ASSERT_EQ(diags.errors.size(), 2u);
  for (const auto& error : diags.errors) {
    EXPECT_EQ(error,
              "cannot rewrite loop condition inside a macro expansion: "
              "it overlaps another replacement of the same invocation");
  }
}

// An anchor outside the invocation's recorded tokens has no honest slot:
// the edit is rejected, never silently mapped onto the nearest token.
TEST(ExpansionSplice, AnchorsOutsideTheInvocationAreRejected) {
  const bool parsed = RunLoop(
      [](const auto& task, const auto& loop, const auto& recording) {
        // The enclosing function begins and ends outside the invocation.
        std::string why;
        auto splice = recording.SpliceFor(loop.getBeginLoc(), &why);
        ASSERT_TRUE(splice) << why;
        EXPECT_FALSE(
            splice->Apply(SpliceEdit::kBefore, task.getBeginLoc(), "x", &why));
        EXPECT_FALSE(
            splice->Apply(SpliceEdit::kAfter, task.getEndLoc(), "x", &why));
        EXPECT_NE(why.find("outside"), std::string::npos) << why;
      },
      "\nvoid Before(Fifo& fifo) { fifo.flush(); }");
  EXPECT_TRUE(parsed);
}

// A member-call edit anchors at the callee name's location: the call's own
// range begin is the receiver, which may live in user source while the
// `.invoke` is macro-owned.
TEST(ExpansionSplice, InvokeMacroEditAnchorsAtTheCalleeName) {
  const std::string code = std::string(kTapaStubDecls) + R"tapa(
#define INVOKE_CONSUME(s, m, n) .invoke(Consume, s, m, n)

void Consume(tapa::istream<float>& in, tapa::mmap<float> mem,
             unsigned long long n) {
  for (unsigned long long i = 0; i < n; ++i) mem[i] = in.read();
}

void Top(tapa::mmap<const float> a, tapa::mmap<float> c,
         unsigned long long n) {
  tapa::stream<float> q;
  tapa::task()
      .invoke(Consume, q, c, n) INVOKE_CONSUME(q, c, n);
}
)tapa";
  const bool parsed = RunRecorded(
      code, "Top",
      [](const auto& task, const auto& stmt, const auto& recording) {
        const auto* expr = llvm::dyn_cast<clang::Expr>(&stmt);
        ASSERT_NE(expr, nullptr);
        const auto* invoke =
            llvm::dyn_cast<clang::CXXMemberCallExpr>(expr->IgnoreImplicit());
        ASSERT_NE(invoke, nullptr);
        const auto callee = invoke->getExprLoc();
        ASSERT_TRUE(callee.isMacroID());
        std::string why;
        auto splice = recording.SpliceFor(callee, &why);
        ASSERT_TRUE(splice) << why;
        EXPECT_EQ(Spelling(task, *splice), "INVOKE_CONSUME(q, c, n)");
        ASSERT_TRUE(
            splice->Apply(SpliceEdit::kBefore, callee, "/*rewritten*/", &why))
            << why;
        EXPECT_NE(splice->Render().find(
                      "/*rewritten*/ invoke ( Consume , q , c , n )"),
                  std::string::npos);
      });
  EXPECT_TRUE(parsed);
}

// The render is a pure function of the recorded spellings: the same header
// seen from two parses (two translation units) with no differing defines
// renders byte-identically, which is what the shared-header byte-identity
// tripwire needs to hold.
TEST(ExpansionSplice, RenderIsIdenticalAcrossParsesOfOneHeader) {
  const auto check = [](const auto&, const auto& loop, const auto& recording) {
    std::string why;
    auto splice = recording.SpliceFor(loop.getBeginLoc(), &why);
    ASSERT_TRUE(splice) << why;
    EXPECT_EQ(splice->Render(), kForEachExpansion);
  };
  EXPECT_TRUE(RunLoop(check));
  EXPECT_TRUE(RunLoop(check, {}, {"-std=c++17", "-Dextra=1"}));
}

}  // namespace
}  // namespace tapa::cc
