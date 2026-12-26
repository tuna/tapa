#ifndef TAPA_CODEGEN_CODE_SINK_H_
#define TAPA_CODEGEN_CODE_SINK_H_

#include <initializer_list>
#include <string>

#include "llvm/ADT/StringRef.h"

namespace tapa::cc {

// Append a task's preamble directly to its source text. A wrapper
// indents each generated line, including an explicit blank line.
class CodeSink {
 public:
  explicit CodeSink(bool indent = false) : indent_(indent) {}

  // Raw delimiters surround the generated lines without affecting indentation.
  template <typename... Parts>
  void Append(const Parts&... parts) {
    ((code_ += parts), ...);
  }

  template <typename... Parts>
  void Line(const Parts&... parts) {
    if (started_) code_ += '\n';
    started_ = true;
    if (indent_) code_ += "  ";
    Append(parts...);
  }

  void Pragma(std::initializer_list<llvm::StringRef> parts) {
    Line("#pragma");
    for (auto part : parts) Append(' ', part);
  }

  bool HasLines() const { return started_; }
  const std::string& Str() const { return code_; }

 private:
  bool indent_;
  bool started_ = false;
  std::string code_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_CODE_SINK_H_
