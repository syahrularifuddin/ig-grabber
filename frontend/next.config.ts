import type { NextConfig } from "next";

// Proxy /api and /download to the Rust backend so the browser talks
// same-origin only. Override with BACKEND_URL when deploying.
const backend = process.env.BACKEND_URL ?? "http://localhost:8080";

const nextConfig: NextConfig = {
  eslint: { ignoreDuringBuilds: true },
  // The rewrite proxy drops requests after 30s by default; the
  // not-following-back lookup walks paced follower lists for minutes.
  experimental: { proxyTimeout: 10 * 60 * 1000 },
  async rewrites() {
    return [
      { source: "/api/:path*", destination: `${backend}/api/:path*` },
      { source: "/download", destination: `${backend}/download` },
    ];
  },
};

export default nextConfig;
