#ifndef TAPA_FRONTEND_VENDOR_SCAN_H_
#define TAPA_FRONTEND_VENDOR_SCAN_H_

namespace clang {
class CallExpr;
class Preprocessor;
class SourceLocation;
class SourceManager;
}  // namespace clang
namespace llvm {
class StringRef;
}

namespace tapa::cc {

// The optional index checks suggest portable alternatives for vendor headers,
// pragmas and wait intrinsics in user code. All three only emit remarks.
void AttachVendorPragmas(clang::Preprocessor& pp);
void ScanVendorInclude(const clang::SourceManager& sm,
                       clang::SourceLocation loc, llvm::StringRef name);
void ScanVendorCall(const clang::CallExpr& call);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_VENDOR_SCAN_H_
