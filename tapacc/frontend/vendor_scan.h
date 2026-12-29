#ifndef TAPA_FRONTEND_VENDOR_SCAN_H_
#define TAPA_FRONTEND_VENDOR_SCAN_H_

namespace clang {
class CallExpr;
class Preprocessor;
class SourceLocation;
class SourceManager;
class Token;
}  // namespace clang
namespace llvm {
template <typename T>
class ArrayRef;
class StringRef;
}  // namespace llvm

namespace tapa::cc {

// The optional index checks suggest portable alternatives for vendor headers,
// pragmas and wait intrinsics in user code. All three only emit remarks.
void ScanVendorPragma(clang::Preprocessor& pp,
                      llvm::ArrayRef<clang::Token> tokens);
void ScanVendorInclude(const clang::SourceManager& sm,
                       clang::SourceLocation loc, llvm::StringRef name);
void ScanVendorCall(const clang::CallExpr& call);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_VENDOR_SCAN_H_
