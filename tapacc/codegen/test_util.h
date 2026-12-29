#ifndef TAPA_CODEGEN_TEST_UTIL_H_
#define TAPA_CODEGEN_TEST_UTIL_H_

#include <map>
#include <memory>
#include <string>
#include <system_error>
#include <vector>

#include "gtest/gtest.h"

#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/Support/FileSystem.h"
#include "llvm/Support/MemoryBuffer.h"

#include "tree_writer.h"

namespace tapa::cc::test_support {

// Install preprocessing hooks before the first token, then inspect the
// completed TU while its AST and SourceManager are still alive.
inline bool RunClang(const std::string& code,
                     const std::vector<std::string>& args,
                     const std::string& file, const char* tool,
                     const clang::tooling::FileContentMappings& mapped,
                     SourcePass pass, InspectSource inspect,
                     clang::DiagnosticConsumer* diags = nullptr) {
  return RunSource(
      [&](auto& factory) {
        return clang::tooling::runToolOnCodeWithArgs(
            factory.create(), code, args, file, tool,
            std::make_shared<clang::PCHContainerOperations>(), mapped);
      },
      pass, /*single=*/false, diags, inspect);
}

// A fresh output tree for each invocation, scoped to its test by default.
inline std::string TempRoot(std::string root = {}) {
  if (root.empty()) {
    const auto* test = testing::UnitTest::GetInstance()->current_test_info();
    root =
        testing::TempDir() + "/" + test->test_suite_name() + "/" + test->name();
  }
  EXPECT_FALSE(llvm::sys::fs::remove_directories(root, /*IgnoreErrors=*/false));
  EXPECT_FALSE(llvm::sys::fs::create_directories(root));
  return root;
}

inline std::string TempRoot(const std::string& suite, const std::string& name) {
  return TempRoot(testing::TempDir() + "/" + suite + "/" + name);
}

// The file's bytes, or empty (with a failed expectation) when unreadable.
inline std::string ReadFile(const std::string& path) {
  const auto buffer = llvm::MemoryBuffer::getFile(path);
  EXPECT_TRUE(buffer) << path;
  return buffer ? (*buffer)->getBuffer().str() : std::string();
}

// Every file under `root`, as "<relative path> -> <bytes>" (the tree
// manifest excluded).
inline std::map<std::string, std::string> ReadTree(const std::string& root) {
  std::map<std::string, std::string> files;
  namespace fs = llvm::sys::fs;
  std::error_code ec;
  for (fs::recursive_directory_iterator it(root, ec, /*follow_symlinks=*/false),
       end;
       !ec && it != end; it.increment(ec)) {
    if (it->type() == fs::file_type::directory_file) continue;
    const auto& path = it->path();
    const auto key = llvm::StringRef(path).drop_front(root.size()).ltrim('/');
    if (key != ".tapa-tree-manifest") files.emplace(key.str(), ReadFile(path));
  }
  EXPECT_FALSE(ec) << root << " " << ec.message();
  return files;
}

}  // namespace tapa::cc::test_support

#endif  // TAPA_CODEGEN_TEST_UTIL_H_
