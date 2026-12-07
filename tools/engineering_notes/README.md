# Publishing engineering notes

The Markdown under `engineering-notes/` is the source. Add an article as
`engineering-notes/<slug>/index.md` with `title`, `date`, and `description`
in its YAML front matter. Keep figures next to the article and use relative
links. The standalone index lists articles by date.

From the repository root, preview with Hugo 0.171.1:

```sh
hugo server --config tools/engineering_notes/hugo.toml --noBuildLock \
  --baseURL http://localhost:1313/otel-arrow/engineering-notes/
```

Open <http://localhost:1313/otel-arrow/engineering-notes/>. For a static build,
run `hugo --config tools/engineering_notes/hugo.toml --noBuildLock`; the output
is `dist/engineering-notes/`.

On upstream `main`, the publishing workflow copies only the rendered notes to
`docs/engineering-notes/` on the `benchmarks` branch. Other Hugo sites can mount
the `engineering-notes/` Markdown directory as a content section without
importing this site's templates or generated HTML.
