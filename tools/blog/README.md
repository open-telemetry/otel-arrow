# Publishing the OTel-Arrow Blog

The Markdown under `blog/` is the source. Add an article as
`blog/<slug>/index.md` with `title`, `date`, and `description`
in its YAML front matter. Keep figures next to the article and use relative
links. The standalone index lists articles by date.

From the repository root, preview with Hugo 0.171.1:

```sh
hugo server --config tools/blog/hugo.toml --noBuildLock \
  --baseURL http://localhost:1313/otel-arrow/blog/
```

Open <http://localhost:1313/otel-arrow/blog/>. For a static build,
run `hugo --config tools/blog/hugo.toml --noBuildLock`; the output
is `dist/blog/`.

On upstream `main`, the publishing workflow copies only the rendered blog to
`docs/blog/` on the `benchmarks` branch. Other Hugo sites can mount
the `blog/` Markdown directory as a content section without
importing this site's templates or generated HTML.
