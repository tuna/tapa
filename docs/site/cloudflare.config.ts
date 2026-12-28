// Both origins serve static files. Keep the executable installer isolated.
export default ({ mode }: { mode: string }) => {
  const installer = mode === "installer";
  return {
    worker: {
      name: installer ? "tapa-sh" : "tapa-build",
      compatibilityDate: "2026-12-26",
      // Custom domains are provisioned once in Cloudflare, outside asset deploys.
      workersDev: false,
      previewUrls: false,
      assets: {
        htmlHandling: "auto-trailing-slash",
        notFoundHandling: installer ? "none" : "404-page",
      },
      observability: {
        enabled: true,
        redactQueryString: true,
        headSamplingRate: 0.01,
        traces: { enabled: true, headSamplingRate: 0.01 },
      },
    },
  };
};
