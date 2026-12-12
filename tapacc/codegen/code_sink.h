#ifndef TAPA_CODEGEN_CODE_SINK_H_
#define TAPA_CODEGEN_CODE_SINK_H_

#include <initializer_list>
#include <string>
#include <vector>

#include "llvm/ADT/StringExtras.h"
#include "llvm/ADT/StringRef.h"

namespace tapa::cc {

// Accumulates generated lines and pragmas for a task body preamble.
class CodeSink {
 public:
  void Line(llvm::StringRef line) { lines_.push_back(line.str()); }

  void Pragma(std::initializer_list<llvm::StringRef> parts) {
    lines_.push_back("#pragma " + llvm::join(parts, " "));
  }

  const std::vector<std::string>& Lines() const { return lines_; }
  std::string Str() const { return llvm::join(lines_, "\n"); }

  // A generated template or mover wrapper. An upper task's shell
  // consists of the preamble alone.
  std::string Wrapper(const std::string& name,
                      const std::vector<std::string>& params,
                      llvm::StringRef callee,
                      const std::vector<std::string>& args,
                      llvm::StringRef specifier = {}) const {
    std::string code = "\n\n" + specifier.str() + "void " + name + "(" +
                       llvm::join(params, ", ") + ") {\n";
    for (const auto& line : lines_) code += "  " + line + "\n";
    if (!callee.empty())
      code += "  " + callee.str() + "(" + llvm::join(args, ", ") + ");\n";
    return code + "}\n";
  }

 private:
  std::vector<std::string> lines_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_CODE_SINK_H_
