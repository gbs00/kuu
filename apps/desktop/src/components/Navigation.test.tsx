// @vitest-environment jsdom
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { ArticleList } from "./ArticleList.js";
import { Sidebar } from "./Sidebar.js";

it("keeps clip and settings actions without a stress benchmark entry", () => {
  const host = document.createElement("div");
  host.innerHTML = renderToStaticMarkup(
    <Sidebar
      active="inbox"
      onSelect={vi.fn()}
      ingestStatus={null}
      onOpenQuickClip={vi.fn()}
      onOpenSettings={vi.fn()}
    />
  );
  const labels = Array.from(host.querySelectorAll("button"), (button) => button.textContent);
  expect(labels).toContain("手动剪存");
  expect(labels).toContain("设置");
  expect(host.textContent).not.toContain("性能压测");
});

it.each([false, true])("shows only the article count in the list header (embedded=%s)", (embedded) => {
  const host = document.createElement("div");
  const page = { items: [], totalCount: 37, hasMore: true, elapsedMs: 12.3 };
  host.innerHTML = renderToStaticMarkup(
    <ArticleList
      {...page}
      embedded={embedded}
      selectedId={null}
      search=""
      loading={false}
      onSearchChange={vi.fn()}
      onSelect={vi.fn()}
      onLoadMore={vi.fn()}
    />
  );
  expect(host.querySelector(".search-meta")?.textContent).toBe("共 37 篇");
  expect(host.textContent).not.toMatch(/耗时|ms/i);
});
