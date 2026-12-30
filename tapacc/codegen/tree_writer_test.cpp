// Unit tests for the rewritten-tree writer (tree_writer.h): include
// recording, mirror layout, include-line rewriting, #line re-snap, and the
// write/skip/determinism contract. The multi-file compositions parse
// virtual sources mapped at absolute paths (the frontend-test pattern);
// each tree materializes under its own tempdir.

#include "tree_writer.h"

#include <sys/resource.h>

#include <csignal>
#include <cstdlib>
#include <map>
#include <memory>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Frontend/FrontendActions.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/STLFunctionalExtras.h"
#include "llvm/Support/FileSystem.h"
#include "llvm/Support/Path.h"
#include "llvm/Support/raw_ostream.h"

#include "test_util.h"

namespace tapa::cc {
namespace {

using clang::tooling::FileContentMappings;
using test_support::ReadFile;
using test_support::ReadTree;
using test_support::TempRoot;

struct RunResult {
  bool ok = false;
  std::string error;
  std::vector<IncludeDirective> log;
};

// Record includes and apply any edits before the TU releases its source
// manager. A second TU may legitimately fail AddTu on a divergent header.
RunResult ParseInto(
    TreeWriter& writer, size_t tu, const std::string& code,
    const std::vector<std::string>& args, const FileContentMappings& files,
    llvm::function_ref<void(EditSink&)> edit = [](auto&) {}) {
  RunResult result;
  const bool parsed = test_support::RunClang(
      code, args, writer.main_files().at(tu), "tree_writer_test", files,
      SourcePass::kRewrite,
      [&](clang::ASTContext& ctx, const auto& log, const auto* tokens) {
        result.log = log;
        auto mirrored = MirrorFiles(ctx, writer.main_files(), result.log);
        writer.Index(mirrored);
        EditSink edits(ctx, std::move(mirrored), *tokens);
        edit(edits);
        result.ok = writer.AddTu(edits, result.log, &result.error);
      });
  EXPECT_TRUE(parsed);
  result.ok = parsed && result.ok;
  return result;
}

// The multi-file composition shared by the writer-level tests: one TU
// including an in-root header (kept), an out-of-root header via -I
// (rewritten to its _external spelling), and a system header via -isystem
// (not mirrored at all).
constexpr char kMainCode[] = R"tapa(#include "keep.h"
#include "move.h"
#include <syshdr.h>
int main() { return kept() + moved(); }
)tapa";

RunResult RunComposition(const std::string& out_root) {
  TreeWriter writer(out_root, {"/w/src/main.cpp"});
  auto result = ParseInto(
      writer, 0, kMainCode, {"-std=c++17", "-I/w/vendor", "-isystem/w/sys"},
      {{"/w/src/keep.h", "inline int kept() { return 1; }\n"},
       {"/w/vendor/move.h", "inline int moved() { return 2; }\n"},
       {"/w/sys/syshdr.h", "#define SYSHDR 0\n"}});
  EXPECT_TRUE(result.ok) << result.error;
  if (result.ok) result.ok = writer.Write(&result.error);
  return result;
}

// ── (a) src-root computation ──────────────────────────────────────────────

TEST(TreeLayout, SrcRootIsDeepestCommonAncestor) {
  EXPECT_EQ(TreeLayout::SrcRoot({"/a/b/main.cpp"}), "/a/b");
  EXPECT_EQ(TreeLayout::SrcRoot({"/a/b/main.cpp", "/a/other.cpp"}), "/a");
  // Nested dirs: the root stops at the shared directory, not deeper.
  EXPECT_EQ(TreeLayout::SrcRoot({"/a/b/c/m.cpp", "/a/b/n.cpp"}), "/a/b");
  EXPECT_EQ(TreeLayout::SrcRoot({"/main.cpp"}), "/");
}

TEST(TreeLayout, InRootHonorsComponentBoundaries) {
  const TreeLayout layout("/a");
  EXPECT_TRUE(layout.InRoot("/a/x.cpp"));
  EXPECT_TRUE(layout.InRoot("/a/b/x.cpp"));
  // "/ab" shares the string prefix but not the directory.
  EXPECT_FALSE(layout.InRoot("/ab/x.cpp"));
  EXPECT_FALSE(layout.InRoot("/a"));
  EXPECT_EQ(layout.InRootKey("/a/b/x.cpp"), "b/x.cpp");

  const TreeLayout fs_root("/");
  EXPECT_TRUE(fs_root.InRoot("/x.cpp"));
  EXPECT_EQ(fs_root.InRootKey("/x.cpp"), "x.cpp");
}

// ── (b) _external buckets and collision ───────────────────────────────────

TEST(TreeLayout, OutOfRootFilesLandInDigestBuckets) {
  // sha256("/opt/vendor/util.h") starts c3f5a749 (lowercase hex).
  EXPECT_EQ(TreeLayout::ExternalKey("/opt/vendor/util.h"),
            "_external/c3f5a749/util.h");
  // Same path, same bucket; distinct paths, distinct buckets.
  EXPECT_EQ(TreeLayout::ExternalKey("/opt/vendor/util.h"),
            TreeLayout::ExternalKey("/opt/vendor/util.h"));
  EXPECT_NE(TreeLayout::ExternalKey("/opt/vendor/util.h"),
            TreeLayout::ExternalKey("/opt/vendor2/util.h"));
}

TEST(TreeWriter, KeyCollisionIsAHardError) {
  // An in-root file can occupy a vendor header's key or a parent of it.
  const std::string outside = "/elsewhere/foo.h";
  const auto key = TreeLayout::ExternalKey(outside);
  for (const auto& name : {key, std::string("_external")}) {
    const auto root = TempRoot();
    TreeWriter writer(root, {"/root/main.cpp"});
    const std::string squatter = "/root/" + name;
    const auto run =
        ParseInto(writer, 0, "#include <foo.h>\n#include \"" + name + "\"\n",
                  {"-I/elsewhere"}, {{outside, ""}, {squatter, ""}});
    ASSERT_TRUE(run.ok) << run.error;
    std::string error;
    EXPECT_FALSE(writer.Write(&error));
    EXPECT_TRUE(ReadTree(root).empty());
    EXPECT_NE(error.find(name), std::string::npos);
    if (name != key) continue;
    EXPECT_NE(error.find("two distinct files"), std::string::npos);
    EXPECT_NE(error.find(outside), std::string::npos);
    EXPECT_NE(error.find(squatter), std::string::npos);
  }
}

// ── Recording + rewriting ─────────────────────────────────────────────────

TEST(IncludeRecorder, RecordsResolutionKindAndSpelling) {
  const RunResult run = RunComposition(TempRoot("tree_writer", "records"));
  ASSERT_TRUE(run.ok) << run.error;
  ASSERT_EQ(run.log.size(), 3u);
  for (const auto& record : run.log)
    ASSERT_TRUE(record.writer && record.target);

  const IncludeDirective& keep = run.log[0];
  EXPECT_EQ(keep.writer->path, "/w/src/main.cpp");
  EXPECT_EQ(keep.spelling, "keep.h");
  EXPECT_FALSE(keep.angled);
  EXPECT_EQ(keep.search, IncludeDirective::kUser);
  EXPECT_EQ(keep.target->path, "/w/src/keep.h");

  const IncludeDirective& move = run.log[1];
  EXPECT_EQ(move.spelling, "move.h");
  EXPECT_FALSE(move.angled);
  EXPECT_EQ(move.search, IncludeDirective::kUser);
  EXPECT_EQ(move.target->path, "/w/vendor/move.h");

  const IncludeDirective& sys = run.log[2];
  EXPECT_EQ(sys.spelling, "syshdr.h");
  EXPECT_TRUE(sys.angled);
  EXPECT_EQ(sys.search, IncludeDirective::kSystem);
  EXPECT_EQ(sys.target->path, "/w/sys/syshdr.h");
}

TEST(TreeWriter, HardLinksShareOnlyOnceGuardedMirrors) {
  struct Header {
    const char* body;
    bool once, reentered;
  };
  for (const auto& [body, once, reentered] :
       {Header{"#pragma once\n#include \"local.h\"\n", true, false},
        Header{"#ifndef SEEN\n#define SEEN\n#include \"local.h\"\n#endif\n",
               false, false},
        Header{"#include \"local.h\"\n", false, true}}) {
    SCOPED_TRACE(body);
    namespace fs = llvm::sys::fs;
    const auto root = CanonicalPath(TempRoot());
    ASSERT_FALSE(fs::create_directory(root + "/sub"));
    std::error_code ec;
    for (const auto* name : {"/real.h", "/sub/copy.h"}) {
      llvm::raw_fd_ostream(root + name, ec) << body;
      ASSERT_FALSE(ec);
    }
    ASSERT_FALSE(fs::create_symlink(root + "/real.h", root + "/sub/sym.h"));
    ASSERT_FALSE(fs::create_hard_link(root + "/real.h", root + "/again.h"));

    TreeWriter writer(root + "/out", {root + "/main.cpp"});
    auto run = ParseInto(
        writer, 0,
        "#include <sym.h>\n#include \"again.h\"\n"
        "#include \"sub/copy.h\"\n",
        {"-isystem", root + "/sub"},
        {{root + "/sub/local.h", "#pragma once\n"},
         {root + "/local.h", "#pragma once\n"}},
        [](EditSink& edits) {
          for (const auto& [path, buffer] : edits.buffers())
            for (const auto id : buffer.files())
              EXPECT_EQ(edits.BufferForLocation(
                            edits.getSourceMgr().getLocForStartOfFile(id)),
                        &buffer)
                  << path;
        });
    ASSERT_TRUE(run.ok) << run.error;
    ASSERT_TRUE(writer.Write(&run.error)) << run.error;
    const auto tree = ReadTree(root + "/out");
    const std::string alias = once ? "real.h" : "again.h";
    EXPECT_NE(tree.at("main.cpp")
                  .find("#include <real.h>\n#include \"" + alias +
                        "\"\n#include \"sub/copy.h\"\n"),
              std::string::npos);
    EXPECT_EQ(tree.count("again.h"), !once);
    EXPECT_EQ(tree.count("local.h"), reentered);
    EXPECT_NE(tree.at("real.h").find("#include \"sub/local.h\""),
              std::string::npos);
    EXPECT_EQ(tree.at("sub/copy.h"), body);
  }
}

TEST(TreeWriter, MirrorsTheTreeAndRewritesOnlyMovedIncludes) {
  const std::string root = TempRoot("tree_writer", "mirror");
  ASSERT_TRUE(RunComposition(root).ok);

  const std::map<std::string, std::string> files = ReadTree(root);
  ASSERT_EQ(files.size(), 3u) << "main + keep.h + one bucketed header";
  EXPECT_NE(files.find("main.cpp"), files.end());
  EXPECT_NE(files.find("keep.h"), files.end());
  // The system header is not mirrored.
  EXPECT_EQ(files.find("syshdr.h"), files.end());

  // Exactly one _external bucket, named by the digest of the moved path.
  const std::string bucket = "_external/4dc19a3d";
  ASSERT_NE(files.find(bucket + "/move.h"), files.end());
  EXPECT_EQ(files.at(bucket + "/move.h"), "inline int moved() { return 2; }\n");
  EXPECT_EQ(files.at("keep.h"), "inline int kept() { return 1; }\n");

  // The quoted include kept its in-root spelling; the moved one points at
  // its bucket; the angle include is untouched.
  EXPECT_EQ(files.at("main.cpp"),
            "#line 1 \"/w/src/main.cpp\"\n#include \"keep.h\"\n#include \"" +
                bucket +
                "/move.h\"\n#include <syshdr.h>\nint main() { return kept() + "
                "moved(); }\n");
}

// An include the mirror cannot resolve as written -- its target reached
// through a user `-I` directory -- moves to the target's tree key, keeping
// its quotes or brackets. Before, the in-root and the angled out-of-root
// spellings were kept, and the HLS compile, whose user `-I` paths follow
// the tree's, picked the unrewritten original behind them.
TEST(TreeWriter, IncludesThroughUserSearchPathsMoveToTheirTreeKeys) {
  const std::string root = TempRoot("tree_writer", "respell");
  TreeWriter writer(root, {"/w/src/main.cpp"});
  const FileContentMappings files{
      {"/w/src/sub/near.h",
       "#include \"leaf.h\"\ninline int near() { return 1; }\n"},
      {"/w/shadow/inc/leaf.h", "#error wrong leaf\n"},
      {"/w/src/inc/leaf.h", "#pragma once\ninline int leaf() { return 2; }\n"},
      {"/w/src/inc/angle.h", "inline int angle() { return 3; }\n"},
      {"/w/vendor/lib/deep.h", "inline int deep() { return 4; }\n"},
      {"/w/vendor/flat/flat.h", "inline int flat() { return 5; }\n"},
  };
  constexpr char kCode[] = R"tapa(#include "sub/near.h"
#include "leaf.h"
#include <angle.h>
#include <lib/deep.h>
#include <flat.h>
int main() { return near() + leaf() + angle() + deep() + flat(); }
)tapa";
  const auto result =
      ParseInto(writer, 0, kCode,
                {"-std=c++17", "-iquote/w/shadow", "-I/w/src/inc",
                 "-I/w/vendor", "-I/w/vendor/flat"},
                files);
  ASSERT_TRUE(result.ok) << result.error;
  std::string error;
  ASSERT_TRUE(writer.Write(&error)) << error;
  // From sub/, "inc/leaf.h" would hit -iquote before the mirror root.
  EXPECT_EQ(ReadFile(root + "/sub/near.h"),
            "#line 1 \"/w/src/sub/near.h\"\n#include <inc/leaf.h>\n"
            "inline int near() { return 1; }\n");
  EXPECT_EQ(ReadFile(root + "/main.cpp"),
            "#line 1 \"/w/src/main.cpp\"\n#include \"sub/near.h\"\n"
            "#include \"inc/leaf.h\"\n#include <inc/angle.h>\n#include <" +
                TreeLayout::ExternalKey("/w/vendor/lib/deep.h") +
                ">\n#include <flat.h>\nint main() { return near() + leaf() + "
                "angle() + deep() + flat(); }\n");
}

// A header included twice (an X-macro list) is one file sighted at two
// directive sites; each site is respelled. Only the first used to be, so
// the second reached the original behind the user's `-I`.
TEST(TreeWriter, EveryIncludeSiteIsRespelled) {
  const std::string root = TempRoot("tree_writer", "twice");
  TreeWriter writer(root, {"/w/src/main.cpp"});
  const FileContentMappings files{
      {"/w/src/inc/ops.def", "OP(add)\n"},
      {"/w/vendor/more.def", "OP(sub)\n"},
  };
  constexpr char kCode[] = R"tapa(#define OP(x) int x();
#include "ops.def"
#include "more.def"
#undef OP
#define OP(x) int x() { return 0; }
#include "ops.def"
#include "more.def"
)tapa";
  const auto result = ParseInto(
      writer, 0, kCode, {"-std=c++17", "-I/w/src/inc", "-I/w/vendor"}, files);
  ASSERT_TRUE(result.ok) << result.error;
  std::string error;
  ASSERT_TRUE(writer.Write(&error)) << error;
  const std::string more =
      "#include \"" + TreeLayout::ExternalKey("/w/vendor/more.def") + "\"\n";
  EXPECT_EQ(ReadFile(root + "/main.cpp"),
            "#line 1 \"/w/src/main.cpp\"\n#define OP(x) int x();\n"
            "#include \"inc/ops.def\"\n" +
                more +
                "#undef OP\n#define OP(x) int x() { return 0; }\n"
                "#include \"inc/ops.def\"\n" +
                more);
}

// ── (d) #line re-snap ─────────────────────────────────────────────────────

// clang-format formats the contents of R"cpp(...)" literals; these
// fixtures are byte-exact inputs, so they use a delimiter it leaves alone.
constexpr char kLinesCode[] = R"tapa(int one;
void f() {
  one = 1;
}
int two;
)tapa";

constexpr char kBody[] = "void f() {\n  one = 1;\n}";
constexpr char kLongerBody[] = "void f() {\n  one = 1;\n  one += 1;\n}";

auto ParseMain(llvm::StringRef code = kLinesCode) {
  auto ast = clang::tooling::buildASTFromCodeWithArgs(code, {"-std=c++17"},
                                                      "main.cpp");
  if (!ast) throw std::runtime_error("could not parse main.cpp");
  return ast;
}

// All edits, including the second edit to a file, use original coordinates.
clang::CharSourceRange RangeOf(clang::SourceManager& sm, llvm::StringRef text) {
  const auto main = sm.getMainFileID();
  const auto offset = sm.getBufferData(main).find(text);
  if (offset == llvm::StringRef::npos)
    throw std::out_of_range("missing text in main.cpp: " + text.str());
  const auto begin = sm.getLocForStartOfFile(main).getLocWithOffset(offset);
  return clang::CharSourceRange::getCharRange(
      begin, begin.getLocWithOffset(text.size()));
}

struct MainFile {
  explicit MainFile(llvm::StringRef code = kLinesCode)
      : MainFile(ParseMain(code), "/src/main.cpp") {}
  MainFile(std::unique_ptr<clang::ASTUnit> unit, const std::string& path)
      : ast(std::move(unit)),
        edits(ast->getASTContext(), {{path, {sm.getMainFileID()}}}, recording),
        buffer(*edits.BufferForPath(path)) {}
  std::unique_ptr<clang::ASTUnit> ast;
  clang::SourceManager& sm = ast->getSourceManager();
  TokenRecording recording{sm, {}, {}};
  EditSink edits;
  TreeFileBuffer& buffer;
};

TEST(TreeFileBuffer, MultiLineReplacementResnapsWithLineMarker) {
  MainFile file;

  // Replace f's 3-line definition with a 4-line one (+1 line): the edit
  // itself shifts `int two;` down, so a marker must pin it back to line 5.
  const auto body = RangeOf(file.sm, kBody);
  ASSERT_TRUE(file.buffer.ReplaceWithLineResnap(body, kLongerBody));
  // Exact bytes: the marker names the original file and the original line
  // of the text following the edit.
  EXPECT_EQ(file.buffer.Render(),
            "#line 1 \"/src/main.cpp\"\n"
            "int one;\n"
            "void f() {\n"
            "  one = 1;\n"
            "  one += 1;\n"
            "}\n"
            "\n"
            "#line 5 \"/src/main.cpp\"\n"
            "int two;\n");
}

TEST(TreeFileBuffer, UserLineDirectivesSurviveEdits) {
  constexpr char code[] = R"tapa(#line 100 "logical.cpp"
int one;
void f() {
  one = 1;
}
static_assert(__LINE__ == 104);
static_assert(__builtin_strcmp(__FILE__, "logical.cpp") == 0);
)tapa";
  MainFile file(code);

  const auto body = RangeOf(file.sm, kBody);
  // Synthetic text uses the presumed anchor line, while retaining TAPA's
  // distinct physical-source identity.
  EXPECT_EQ(file.buffer.SyntheticLead(body.getBegin(), "generated\ntext"),
            "\n#line 101 \"tapa:/src/main.cpp\"\ngenerated\ntext");
  ASSERT_TRUE(file.buffer.ReplaceWithLineResnap(body, kLongerBody));

  const std::string rendered = file.buffer.Render();
  // The initial physical adoption remains; the post-edit marker restores
  // the user's presumed file and line instead of resetting to main.cpp:6.
  EXPECT_TRUE(llvm::StringRef(rendered).starts_with(
      "#line 1 \"/src/main.cpp\"\n#line 100 \"logical.cpp\"\n"));
  EXPECT_NE(rendered.find("#line 104 \"logical.cpp\"\nstatic_assert"),
            std::string::npos)
      << rendered;
  // Compile the edited bytes: these assertions check the actual predefined
  // __LINE__ and __FILE__ values after the re-snap, not just marker text.
  EXPECT_TRUE(clang::tooling::runToolOnCodeWithArgs(
      std::make_unique<clang::SyntaxOnlyAction>(), rendered,
      std::vector<std::string>{"-std=c++17"}, "main.cpp"));
}

TEST(TreeFileBuffer, LineMarkersPreserveFilenameEscapes) {
  constexpr char path[] = R"tapa(/src/q\"4.cpp)tapa";
  constexpr char code[] = R"tapa(
static_assert(__builtin_strcmp(__FILE__, "/src/q\\\"4.cpp") == 0, "physical");
#line 81 "C:\\src\\λ\\123\?\?=.cpp"
static_assert(__LINE__ == 81, "line");
static_assert(__builtin_strcmp(__FILE__, "C:\\src\\λ\\123\?\?=.cpp") == 0, "logical");
)tapa";
  const std::vector<std::string> args{"-std=c++14", "-Werror"};
  auto ast = clang::tooling::buildASTFromCodeWithArgs(code, args, path);
  ASSERT_TRUE(ast);
  MainFile file(std::move(ast), path);
  const auto at = RangeOf(file.sm, "static_assert(__LINE__").getBegin();
  ASSERT_FALSE(file.edits.InsertTextBefore(at, R"tapa(
static_assert(__builtin_strcmp(__FILE__, "tapa:/src/q\\\"4.cpp") == 0, "generated");
)tapa"));
  EXPECT_TRUE(clang::tooling::runToolOnCodeWithArgs(
      std::make_unique<clang::SyntaxOnlyAction>(), file.buffer.Render(), args,
      "mirror.cpp"));
}

TEST(TreeFileBuffer, ForeignInsertionAtMarkerOffsetDoesNotGlueTheMarker) {
  // A guard edge and a helper's inline attribute can land at the same
  // offset; the `#line` re-snap must still start its own line. This is the
  // lu_decompose gluing bug: ` __attribute__((noinline)) #line 480 "..."`
  // was emitted as one line, which no compiler parses.
  MainFile file;

  const auto body = RangeOf(file.sm, kBody);
  const auto last_token = body.getEnd().getLocWithOffset(-1);
  ASSERT_FALSE(
      file.edits.InsertTextAfter(body.getBegin(), "#ifdef TAPA_TASK_DEF_F\n"));
  ASSERT_FALSE(file.edits.InsertTextAfterToken(last_token,
                                               "#else\nvoid f();\n#endif\n"));
  // The foreign insertion: an attribute at the next declaration's begin —
  // the exact offset the guard's closing marker also targets.
  const auto helper = body.getEnd().getLocWithOffset(2);
  ASSERT_FALSE(
      file.edits.InsertTextBefore(helper, " __attribute__((noinline)) "));

  const std::string rendered = file.buffer.Render();
  // No line may contain non-directive text ahead of `#line`.
  size_t pos = 0;
  while ((pos = rendered.find("#line", pos)) != std::string::npos) {
    const size_t line_start = rendered.rfind('\n', pos);
    const std::string before = rendered.substr(
        line_start == std::string::npos ? 0 : line_start + 1,
        pos - (line_start == std::string::npos ? 0 : line_start + 1));
    EXPECT_TRUE(before.empty()) << "marker glued to preceding text: " << before;
    ++pos;
  }
  // The attribute survives, before its own declaration.
  EXPECT_NE(rendered.find("__attribute__((noinline))"), std::string::npos);
}

TEST(EditSink, DeclEditsResnapInsideTheFile) {
  MainFile file(ParseMain(), "main.cpp");
  auto& edits = file.edits;
  edits.Describe("function 'f'");

  const auto brace =
      RangeOf(file.sm, "void f() {").getEnd().getLocWithOffset(-1);
  ASSERT_FALSE(edits.InsertTextAfterToken(brace, "\n  int inserted;"));

  EXPECT_EQ(file.buffer.Render(),
            "#line 1 \"main.cpp\"\n"
            "int one;\n"
            "void f() {\n"
            "#line 2 \"tapa:main.cpp\"\n"
            "\n"
            "  int inserted;\n"
            "\n"
            "#line 3 \"main.cpp\"\n"
            "  one = 1;\n"
            "}\n"
            "int two;\n");

  // A later replacement consumes changes to the last token, preserving
  // insertions at both ends, even when the replacement changes length.
  const auto begin = RangeOf(file.sm, "one = 1").getBegin();
  const clang::SourceRange assignment(begin, begin.getLocWithOffset(6));
  ASSERT_FALSE(edits.InsertTextBefore(begin, "/*a*/"));
  ASSERT_FALSE(edits.InsertTextAfterToken(assignment.getEnd(), "/*b*/"));
  ASSERT_FALSE(edits.ReplaceText(assignment.getEnd(), "12345"));
  ASSERT_FALSE(edits.ReplaceText(assignment, "one = 42"));
  EXPECT_NE(file.buffer.Render().find("/*a*/one = 42/*b*/;"),
            std::string::npos);
  ASSERT_FALSE(edits.RemoveText(assignment));
  EXPECT_NE(file.buffer.Render().find("/*a*//*b*/;"), std::string::npos);
}

TEST(TreeFileBuffer, GuardWrappingResnapsBothHalves) {
  MainFile file;

  const auto body = RangeOf(file.sm, kBody);
  // A SourceRange end names the START of the last token (the closing
  // brace), the way AST ranges do; InsertTextAfterToken extends past it itself.
  const auto last_token = body.getEnd().getLocWithOffset(-1);
  ASSERT_FALSE(
      file.edits.InsertTextAfter(body.getBegin(), "#ifdef TAPA_TASK_DEF_F\n"));
  ASSERT_FALSE(file.edits.InsertTextAfterToken(last_token,
                                               "\n#else\nvoid f();\n#endif\n"));
  // The closing text ends the `}` line; the original newline that
  // followed it then reads as a blank line before the marker (still
  // logically line 4), and `int two;` re-snaps to its original line 5.
  EXPECT_EQ(file.buffer.Render(),
            "#line 1 \"/src/main.cpp\"\n"
            "int one;\n"
            "\n"
            "#line 2 \"tapa:/src/main.cpp\"\n"
            "#ifdef TAPA_TASK_DEF_F\n"
            "\n"
            "#line 2 \"/src/main.cpp\"\n"
            "void f() {\n"
            "  one = 1;\n"
            "}\n"
            "#line 4 \"tapa:/src/main.cpp\"\n"
            "\n"
            "#else\n"
            "void f();\n"
            "#endif\n"
            "\n"
            "\n"
            "#line 5 \"/src/main.cpp\"\n"
            "int two;\n");
}

TEST(TreeFileBuffer, LaterEditEarlierInTheFileStillResnaps) {
  MainFile file;

  // Edit the later region first, then the earlier one: both markers are
  // computed in original coordinates, so each pins the text that follows
  // it to that text's original line no matter the application order.
  ASSERT_TRUE(
      file.buffer.ReplaceWithLineResnap(RangeOf(file.sm, kBody), kLongerBody));
  ASSERT_TRUE(file.buffer.ReplaceWithLineResnap(RangeOf(file.sm, "int one;"),
                                                "int one;\nint one_b;"));
  EXPECT_EQ(file.buffer.Render(),
            "#line 1 \"/src/main.cpp\"\n"
            "int one;\n"
            "int one_b;\n"
            "#line 2 \"/src/main.cpp\"\n"
            "void f() {\n"
            "  one = 1;\n"
            "  one += 1;\n"
            "}\n"
            "\n"
            "#line 5 \"/src/main.cpp\"\n"
            "int two;\n");
}

TEST(TreeFileBuffer, LineCountPreservingEditsEmitNoMarker) {
  MainFile file;

  ASSERT_TRUE(file.buffer.ReplaceWithLineResnap(RangeOf(file.sm, "one = 1"),
                                                "one = 2"));
  EXPECT_EQ(file.buffer.Render(),
            "#line 1 \"/src/main.cpp\"\n"
            "int one;\n"
            "void f() {\n"
            "  one = 2;\n"
            "}\n"
            "int two;\n");
}

TEST(TreeFileBuffer, UneditedBuffersRenderByteIdentical) {
  MainFile file;
  EXPECT_EQ(file.buffer.Render(), kLinesCode);
}

// ── (e) same-content skip ─────────────────────────────────────────────────

TEST(TreeWriter, UnchangedBytesAreNotRewritten) {
  const std::string root = TempRoot("tree_writer", "skip");
  ASSERT_TRUE(RunComposition(root).ok);

  // Make every written file read-only: a skipped file is never opened for
  // writing, so the second Write succeeds only if every byte matched.
  for (const auto& [path, content] : ReadTree(root)) {
    (void)content;
    EXPECT_FALSE(llvm::sys::fs::setPermissions(
        root + "/" + path,
        llvm::sys::fs::perms::all_read & ~llvm::sys::fs::perms::all_write));
  }
  const RunResult again = RunComposition(root);
  EXPECT_TRUE(again.ok) << again.error;

  // The skip is a byte comparison: changed on-disk content gets restored.
  EXPECT_FALSE(llvm::sys::fs::setPermissions(root + "/main.cpp",
                                             llvm::sys::fs::perms::all_all));
  {
    std::error_code ec;
    llvm::raw_fd_ostream corrupt(root + "/main.cpp", ec);
    ASSERT_FALSE(ec) << ec.message();
    corrupt << "garbage\n";
  }
  const RunResult restore = RunComposition(root);
  EXPECT_TRUE(restore.ok) << restore.error;
  EXPECT_EQ(ReadFile(root + "/main.cpp"),
            "#line 1 \"/w/src/main.cpp\"\n"
            "#include \"keep.h\"\n#include \"_external/4dc19a3d/move.h\"\n"
            "#include <syshdr.h>\nint main() { return kept() + moved(); }\n");
}

// A reused out_root prunes only files owned by TAPA's earlier mirror. An
// arbitrary existing directory and files added outside TAPA stay intact.
TEST(TreeWriter, OnlyOwnedStaleFilesArePruned) {
  const std::string root = TempRoot("tree_writer", "prune");
  {
    std::error_code ec;
    llvm::raw_fd_ostream(root + "/user.txt", ec) << "keep me\n";
    ASSERT_FALSE(ec) << ec.message();
  }
  ASSERT_TRUE(RunComposition(root).ok);
  EXPECT_EQ(ReadFile(root + "/user.txt"), "keep me\n");

  // This looks like a stale mirror file, but TAPA did not write it.
  {
    std::error_code ec;
    llvm::raw_fd_ostream(root + "/gone.cpp", ec) << "user-owned\n";
    ASSERT_FALSE(ec) << ec.message();
  }

  // Render a later, smaller mirror: keep.h and the external header are now
  // stale files from the first run, while user.txt and gone.cpp are not.
  TreeWriter writer(root, {"/w/src/main.cpp"});
  const auto result =
      ParseInto(writer, 0, "int main() { return 0; }\n", {"-std=c++17"}, {});
  ASSERT_TRUE(result.ok) << result.error;
  std::string error;
  ASSERT_TRUE(writer.Write(&error)) << error;

  const std::map<std::string, std::string> files = ReadTree(root);
  EXPECT_EQ(files.at("main.cpp"), "int main() { return 0; }\n");
  EXPECT_EQ(files.at("user.txt"), "keep me\n");
  EXPECT_EQ(files.at("gone.cpp"), "user-owned\n");
  EXPECT_EQ(files.find("keep.h"), files.end());
  EXPECT_EQ(files.find("_external/4dc19a3d/move.h"), files.end());
}

TEST(TreeWriter, FlushFailureReturnsTheOffendingPath) {
  const auto root = TempRoot("tree_writer", "write_failure");
  // A child can force a buffered write to fail without filling the disk.
  EXPECT_EXIT(
      {
        std::signal(SIGXFSZ, SIG_IGN);
        const rlimit none{};
        if (setrlimit(RLIMIT_FSIZE, &none)) std::_Exit(2);
        const auto run = RunComposition(root);
        std::_Exit(!run.ok && run.error.find("cannot write '" + root + "/") == 0
                       ? 0
                       : 1);
      },
      testing::ExitedWithCode(0), "");
}

TEST(TreeWriter, UnownedOutputCollisionIsRejected) {
  namespace fs = llvm::sys::fs;
  const auto check = [](const std::string& root) {
    const auto run = RunComposition(root);
    EXPECT_FALSE(run.ok);
    EXPECT_NE(run.error.find("unowned"), std::string::npos) << run.error;
    // Detect the collision before any other output is written.
    EXPECT_FALSE(fs::exists(root + "/keep.h"));
  };
  for (const auto* name : {"main.cpp", "_external"}) {
    const auto root = TempRoot();
    const auto file = root + "/" + name;
    std::error_code ec;
    llvm::raw_fd_ostream(file, ec) << "user-owned\n";
    ASSERT_FALSE(ec) << ec.message();
    check(root);
    EXPECT_EQ(ReadFile(file), "user-owned\n");
  }
  const auto root = TempRoot(), other = TempRoot("tree_writer", "unowned");
  ASSERT_FALSE(fs::create_symlink(other, root + "/_external"));
  check(root);
  EXPECT_TRUE(ReadTree(other).empty());
}

// ── (f) determinism ───────────────────────────────────────────────────────

TEST(TreeWriter, IdenticalInputsProduceIdenticalTrees) {
  const std::string root_a = TempRoot("tree_writer", "det_a");
  const std::string root_b = TempRoot("tree_writer", "det_b");
  ASSERT_TRUE(RunComposition(root_a).ok);
  ASSERT_TRUE(RunComposition(root_b).ok);
  EXPECT_EQ(ReadTree(root_a), ReadTree(root_b));

  // Rewriting into an already-written root is a no-op by bytes...
  ASSERT_TRUE(RunComposition(root_a).ok);
  EXPECT_EQ(ReadTree(root_a), ReadTree(root_b));
}

// ── multi-TU ownership ────────────────────────────────────────────────────

TEST(TreeWriter, TwoTusShareTheTreeAndTheirHeaders) {
  // Two TUs under one src root, both including the shared out-of-root
  // header and each their own in-root header. Both TUs' logs feed one
  // writer; the shared headers land once, referenced by both TUs.
  const std::string root = TempRoot("tree_writer", "twotus");
  TreeWriter writer(root, {"/proj/src/a.cpp", "/proj/src/sub/b.cpp"});
  const FileContentMappings files = FileContentMappings{
      {"/w/vendor/move.h", "inline int moved() { return 2; }\n"},
      {"/proj/src/a_helper.h", "inline int a() { return 1; }\n"},
      {"/proj/src/sub/b_helper.h", "inline int b() { return 2; }\n"},
  };
  const std::vector<std::string> args = {"-std=c++17", "-I/w/vendor",
                                         "-I/proj/src"};

  const auto a = ParseInto(writer, 0,
                           "#include \"a_helper.h\"\n#include \"move.h\"\n"
                           "int A() { return a() + moved(); }\n",
                           args, files);
  ASSERT_TRUE(a.ok) << a.error;
  const auto b = ParseInto(
      writer, 1,
      "#include \"b_helper.h\"\n#include \"a_helper.h\"\n#include \"move.h\"\n"
      "int B() { return b() + a() + moved(); }\n",
      args, files);
  ASSERT_TRUE(b.ok) << b.error;

  std::string error;
  ASSERT_TRUE(writer.Write(&error)) << error;
  ASSERT_TRUE(writer.Write(&error)) << error;  // Same files, same owners.

  const std::map<std::string, std::string> tree = ReadTree(root);
  EXPECT_EQ(tree.size(), 5u) << "two TUs, two helpers, one shared bucket";
  EXPECT_NE(tree.find("a.cpp"), tree.end());
  EXPECT_NE(tree.find("sub/b.cpp"), tree.end());
  EXPECT_NE(tree.find("a_helper.h"), tree.end());
  EXPECT_NE(tree.find("sub/b_helper.h"), tree.end());
  const std::string bucket = "_external/4dc19a3d/move.h";
  ASSERT_NE(tree.find(bucket), tree.end());
  // Both TUs reference the bucket; in-root spellings keep resolving in
  // the mirror, so they are untouched.
  EXPECT_EQ(tree.at("a.cpp"),
            "#line 1 \"/proj/src/a.cpp\"\n"
            "#include \"a_helper.h\"\n#include \"" +
                bucket +
                "\"\n"
                "int A() { return a() + moved(); }\n");
  EXPECT_EQ(tree.at("sub/b.cpp"),
            "#line 1 \"/proj/src/sub/b.cpp\"\n"
            "#include \"b_helper.h\"\n#include \"a_helper.h\"\n"
            "#include \"" +
                bucket +
                "\"\n"
                "int B() { return b() + a() + moved(); }\n");
}

// ── per-TU byte-identity tripwire ─────────────────────────────────────────

// Two TUs, one shared in-root header defining a helper. The src root is
// /proj/src, so the header mirrors at "shared.h" and both TUs include it.
RunResult RenameShared(TreeWriter& writer, size_t tu, llvm::StringRef name) {
  constexpr const char* sources[] = {
      "#include \"shared.h\"\nint A() { return shared(); }\n",
      "#include \"shared.h\"\nint B() { return shared() + 1; }\n"};
  return ParseInto(
      writer, tu, sources[tu], {"-std=c++17", "-I/proj/src"},
      {{"/proj/src/shared.h", "int shared() { return 7; }\n"}},
      [&](EditSink& edits) {
        auto& ctx = edits.getASTContext();
        const auto* helper = ctx.getTranslationUnitDecl()
                                 ->lookup(&ctx.Idents.get("shared"))
                                 .find_first<clang::FunctionDecl>();
        ASSERT_NE(helper, nullptr) << "shared.h must define 'shared'";
        edits.Describe("helper 'shared'");
        ASSERT_FALSE(edits.ReplaceText(helper->getLocation(), name))
            << "the test edit was rejected";
      });
}

TEST(TreeWriter, DivergentHeaderRewriteIsAHardError) {
  // The two TUs rewrite the shared header differently (the stand-in for a
  // context-dependent rewrite, e.g. a macro expanding differently per TU):
  // one mirror serves every task variant, so that has no single honest
  // rendering and the second TU's absorption fails, naming both TUs.
  const std::string root = TempRoot("tree_writer", "diverge");
  TreeWriter writer(root, {"/proj/src/a.cpp", "/proj/src/sub/b.cpp"});
  const auto first = RenameShared(writer, 0, "shared_a");
  ASSERT_TRUE(first.ok) << first.error;
  const auto second = RenameShared(writer, 1, "shared_b");
  EXPECT_FALSE(second.ok);
  const auto& error = second.error;
  EXPECT_NE(error.find("'/proj/src/shared.h'"), std::string::npos) << error;
  EXPECT_NE(error.find("'/proj/src/a.cpp'"), std::string::npos) << error;
  EXPECT_NE(error.find("'/proj/src/sub/b.cpp'"), std::string::npos) << error;
  EXPECT_NE(error.find("rewrite identically"), std::string::npos) << error;
}

TEST(TreeWriter, IdenticalHeaderRewritesMergeSilently) {
  // Same header, same rewrite in both TUs: the first sighting owns the
  // bytes, the second agrees, and the tree carries one edited header.
  const std::string root = TempRoot("tree_writer", "converge");
  TreeWriter writer(root, {"/proj/src/a.cpp", "/proj/src/sub/b.cpp"});
  for (size_t tu : {0, 1}) {
    const auto result = RenameShared(writer, tu, "shared_renamed");
    ASSERT_TRUE(result.ok) << result.error;
  }
  std::string error;
  ASSERT_TRUE(writer.Write(&error)) << error;
  const std::map<std::string, std::string> tree = ReadTree(root);
  ASSERT_EQ(tree.size(), 3u);
  EXPECT_EQ(tree.at("shared.h"),
            "#line 1 \"/proj/src/shared.h\"\n"
            "int shared_renamed() { return 7; }\n");
}

}  // namespace
}  // namespace tapa::cc
