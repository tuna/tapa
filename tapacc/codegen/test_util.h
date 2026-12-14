#ifndef TAPA_CODEGEN_TEST_UTIL_H_
#define TAPA_CODEGEN_TEST_UTIL_H_

#include <filesystem>
#include <map>
#include <memory>
#include <string>
#include <vector>

#include "gtest/gtest.h"

#include "clang/AST/ASTConsumer.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Frontend/FrontendAction.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/STLFunctionalExtras.h"
#include "llvm/Support/MemoryBuffer.h"

namespace tapa::cc::test_support {

// Install preprocessing hooks before the first token, then inspect the
// completed TU while its AST and SourceManager are still alive.
inline bool RunClang(
    const std::string& code, const std::vector<std::string>& args,
    const std::string& file, const char* tool,
    const clang::tooling::FileContentMappings& mapped,
    llvm::function_ref<void(clang::CompilerInstance&)> begin,
    llvm::function_ref<void(clang::ASTContext&)> visit = [](auto&) {}) {
  using Begin = decltype(begin);
  using Visit = decltype(visit);
  class Consumer : public clang::ASTConsumer {
   public:
    explicit Consumer(Visit visit) : visit_(visit) {}
    void HandleTranslationUnit(clang::ASTContext& ctx) override { visit_(ctx); }

   private:
    Visit visit_;
  };
  class Action : public clang::ASTFrontendAction {
   public:
    Action(Begin begin, Visit visit) : begin_(begin), visit_(visit) {}
    bool BeginSourceFileAction(clang::CompilerInstance& ci) override {
      begin_(ci);
      return true;
    }
    std::unique_ptr<clang::ASTConsumer> CreateASTConsumer(
        clang::CompilerInstance&, llvm::StringRef) override {
      return std::make_unique<Consumer>(visit_);
    }

   private:
    Begin begin_;
    Visit visit_;
  };
  return clang::tooling::runToolOnCodeWithArgs(
      std::make_unique<Action>(begin, visit), code, args, file, tool,
      std::make_shared<clang::PCHContainerOperations>(), mapped);
}

// Substring test, for EXPECT_TRUE(Contains(...)) readability.
inline bool Contains(const std::string& haystack, const std::string& needle) {
  return haystack.find(needle) != std::string::npos;
}

// A fresh output tree for each invocation, scoped to its test by default.
inline std::string TempRoot(std::string root = {}) {
  if (root.empty()) {
    const auto* test = testing::UnitTest::GetInstance()->current_test_info();
    root =
        testing::TempDir() + "/" + test->test_suite_name() + "/" + test->name();
  }
  std::filesystem::remove_all(root);
  std::filesystem::create_directories(root);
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
  for (const auto& file : std::filesystem::recursive_directory_iterator(root)) {
    if (std::filesystem::is_directory(file.symlink_status())) continue;
    const auto key = file.path().lexically_relative(root).generic_string();
    if (key != ".tapa-tree-manifest")
      files.emplace(key, ReadFile(file.path().string()));
  }
  return files;
}

}  // namespace tapa::cc::test_support

#endif  // TAPA_CODEGEN_TEST_UTIL_H_
