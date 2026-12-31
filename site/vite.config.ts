import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { loadMatrix } from "./matrix.ts";

export default defineConfig({
  base: process.env.VITE_BASE ?? "./",
  plugins: [react(), tailwindcss()],
  define: { __MATRIX__: JSON.stringify(loadMatrix()) },
  build: { outDir: "dist", emptyOutDir: true },
});
