import mdx from "@mdx-js/rollup";
import rehypeShiki from "@shikijs/rehype";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import rehypeSlug from "rehype-slug";
import remarkGfm from "remark-gfm";
import { defineConfig } from "vite";
import { pseudoCode } from "./src/pseudo-code";

export default defineConfig({
  plugins: [
    // Each page of ../docs becomes a component. Tables as GitHub writes them, headings with
    // the ids that GitHub gives them, so links to a heading work in both places, and code
    // with a color for each theme.
    {
      enforce: "pre",
      ...mdx({
        remarkPlugins: [remarkGfm],
        rehypePlugins: [
          rehypeSlug,
          [
            rehypeShiki,
            {
              themes: { light: "github-light-default", dark: "github-dark-default" },
              defaultColor: false,
              // The languages of the code in ../docs and in the guide.
              langs: ["json", "rust", "sh", "sql", pseudoCode],
            },
          ],
        ],
      }),
    },
    react(),
    tailwindcss(),
  ],
  // The pages are outside this directory, where there is no node_modules to find React in.
  resolve: { dedupe: ["react"] },
  server: { fs: { allow: [".."] } },
});
