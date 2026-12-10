import type { Metadata, Viewport } from "next";
import localFont from "next/font/local";
import "./globals.css";

// DM Sans, self-hosted from the npm package (same file halosyahrul.com ships).
// Mono text uses the system stack (--font-mono in globals.css).
const sans = localFont({
  src: "../node_modules/@fontsource-variable/dm-sans/files/dm-sans-latin-wght-normal.woff2",
  weight: "400 700",
  variable: "--font-sans",
  display: "swap",
});

export const metadata: Metadata = {
  title: "IG Grabber — Instagram Downloader",
  description: "Download Instagram reels, photos, thumbnails, profile pictures and stories.",
  manifest: "/manifest.webmanifest",
  // Full icon set, declared explicitly (file conventions would override this
  // block — and Next dedupes icon.svg vs icon.png, dropping the SVG link):
  // crisp SVG for modern browsers, PNG fallbacks for Safari, apple-touch for
  // iOS home screen. Maskable/512 variants ship via the web manifest.
  icons: {
    icon: [
      { url: "/favicon.svg", type: "image/svg+xml" },
      { url: "/icons/icon-192.png", sizes: "192x192", type: "image/png" },
      { url: "/icons/icon-512.png", sizes: "512x512", type: "image/png" },
    ],
    apple: "/icons/apple-touch-icon.png",
  },
};

export const viewport: Viewport = {
  themeColor: [
    { media: "(prefers-color-scheme: light)", color: "#ffffff" },
    { media: "(prefers-color-scheme: dark)", color: "#16181c" },
  ],
};

// Runs before first paint so the saved theme never flashes the wrong colours.
const themeScript = `try{document.documentElement.dataset.theme=localStorage.getItem("theme")||(matchMedia("(prefers-color-scheme: dark)").matches?"dark":"light")}catch(e){}`;

export default function RootLayout({ children }: { children: React.ReactNode }) {
  return (
    // suppressHydrationWarning: the inline script sets data-theme before React hydrates.
    <html lang="en" suppressHydrationWarning>
      <head>
        <script dangerouslySetInnerHTML={{ __html: themeScript }} />
      </head>
      <body className={sans.variable}>
        {children}
      </body>
    </html>
  );
}
