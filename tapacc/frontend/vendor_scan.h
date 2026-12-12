#ifndef TAPA_FRONTEND_VENDOR_SCAN_H_
#define TAPA_FRONTEND_VENDOR_SCAN_H_

namespace clang {
class ASTContext;
class CallExpr;
class Preprocessor;
}  // namespace clang

namespace tapa::cc {

// Vendor-usage soft warnings ("tapa analyze" remarks, decision: warn, never
// fail): scan a translation unit for constructs that tie a program to a
// specific vendor — vendor headers, vendor pragmas, vendor wait intrinsics —
// and point at the portable TAPA alternative for each. AttachVendorScan is
// called once per frontend action (preprocessor phase: includes and pragmas);
// the index walk checks wait-intrinsic calls once the AST is built.
// Both only report locations in the user's own (non-system) source.

// Registers the preprocessor hooks. Call from BeginSourceFileAction.
void AttachVendorScan(clang::Preprocessor& pp);

// Use the index walk for a normal compilation or scan a built TU directly.
void ScanVendorCall(const clang::CallExpr& call);
void ScanVendorAsts(clang::ASTContext& ctx);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_VENDOR_SCAN_H_
