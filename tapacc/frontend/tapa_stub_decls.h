#ifndef TAPA_FRONTEND_TAPA_STUB_DECLS_H_
#define TAPA_FRONTEND_TAPA_STUB_DECLS_H_

#include <memory>
#include <stdexcept>
#include <string>
#include <vector>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Frontend/ASTUnit.h"
#include "clang/Tooling/Tooling.h"

#include "build_program.h"

namespace tapa::cc {

// Minimal stand-in declarations for the TAPA types, prepended to test snippets
// so unit tests don't pull in the full tapa-lib headers. A stream must
// carry state so assignment cannot look like a constant no-op.
// Tests pin line numbers past these declarations, so keep them as written.
// clang-format off
inline constexpr char kTapaStubDecls[] = R"cpp(
  namespace tapa {
  template <typename T>
  struct istream {
    T read();
    T read(void*);
    template <typename U>
    void read(U*, int);
    T peek(void*);
  };
  template <typename T>
  struct ostream {
    void write(const T&);
    template <typename U>
    void write(const U*, int);
    void close(); ostream& operator<<(const T&);
  };
  template <typename T, int Depth = 2>
  struct stream : istream<T>, ostream<T> { int handle = 0; };
  template <typename T, int N, int Depth = 2>
  struct streams { stream<T, Depth> operator[](int) const; };
  template <typename T, int N>
  struct istreams { istream<T> operator[](int) const; };
  template <typename T, int N>
  struct ostreams { ostream<T> operator[](int) const; };
  template <typename T>
  struct mmap {
    T& operator[](unsigned long long);
  };
  template <typename T, int N>
  struct mmaps { mmap<T>& operator[](int); };
  struct burst { template <typename O, typename N> burst(O, N); }; struct request_ostream { void write(long long); void write(const burst&); };
  template <typename T> struct async_mmap { request_ostream read_addr, write_addr; istream<T> read_data; ostream<T> write_data; istream<unsigned char> write_resp; };
  template <typename T, int N, long long S>
  struct hmap {};
  // The same overload set the real headers (tapa-lib/tapa/base/invoke.h)
  // offer, so tests parse the same shapes users write — in particular the
  // name-only overload, whose name_size an argument-position probe would
  // misread as a vector length.
  struct task {
    template <typename Func, typename... Args>
    task& invoke(Func&& func, Args&&... args) {
      return *this;
    }
    template <int mode, typename Func, typename... Args>
    task& invoke(Func&& func, Args&&... args) {
      return *this;
    }
    template <typename Func, typename... Args, unsigned long name_size>
    task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
      return *this;
    }
    template <int mode, typename Func, typename... Args,
              unsigned long name_size>
    task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
      return *this;
    }
    template <int mode, int n, typename Func, typename... Args>
    task& invoke(Func&& func, Args&&... args) {
      return *this;
    }
    template <int mode, int n, typename Func, typename... Args,
              unsigned long name_size>
    task& invoke(Func&& func, const char (&name)[name_size], Args&&... args) {
      return *this;
    }
  };
  struct seq { int pos = 0; };
  struct executable {};
  }  // namespace tapa
)cpp";
// clang-format on

// A test snippet parsed on top of the stub decls: `ast` owns the parsed code,
// so it must outlive every use of `fn` (the function named `probe`).
struct ParsedProbe {
  std::unique_ptr<clang::ASTUnit> ast;
  const clang::FunctionDecl* fn = nullptr;
  const clang::ParmVarDecl* Param(unsigned i = 0) const {
    if (!fn || i >= fn->getNumParams())
      throw std::out_of_range("missing probe parameter " + std::to_string(i));
    return fn->getParamDecl(i);
  }
};

// Parses `code` (appended to the stub decls) and finds `probe` in it.
inline ParsedProbe ParseProbe(const std::string& code) {
  ParsedProbe parsed;
  parsed.ast = clang::tooling::buildASTFromCodeWithArgs(
      std::string(kTapaStubDecls) + "\n" + code + "\n",
      std::vector<std::string>{"-std=c++17"});
  EXPECT_NE(parsed.ast, nullptr);
  if (!parsed.ast) return parsed;
  const auto& ctx = parsed.ast->getASTContext();
  for (const auto* func :
       CollectSourceFunctions(ctx, {ctx.getSourceManager().getMainFileID()}))
    if (func->getNameAsString() == "probe") parsed.fn = func;
  EXPECT_NE(parsed.fn, nullptr);
  return parsed;
}

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_TAPA_STUB_DECLS_H_
