import { Play16Filled } from "@fluentui/react-icons";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Button, LayoutBody, LayoutHeader } from "@visaldb/design";
import { useState } from "react";
import { useParams } from "react-router";
import { getSchema, type QueryResponse, runQuery } from "../api";
import { useBranch } from "../branch";
import { CodeEditor } from "../components/CodeEditor";
import { Loading } from "../components/Loading";
import { Notice } from "../components/Notice";
import { type Bounds, ResizeHandle, useStoredSize } from "../components/ResizeHandle";
import { Results } from "../components/Results";
import { useDark } from "../theme";
import { type Tab, useWorkspace } from "../workspace";

const NO_SCHEMA: Record<string, string[]> = {};

/** The editor, above the results. The most leaves room for the Run bar and some results. */
const EDITOR: Bounds = { min: 96, max: Math.max(240, window.innerHeight - 260), initial: 256 };

const isMac = navigator.platform.toLowerCase().includes("mac");

/** A query: the editor above, what the last run gave below. Its text is kept with its tab. */
export function QueryTab({ tab }: { tab: Extract<Tab, { kind: "query" }> }) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const dark = useDark();
  const dispatch = useWorkspace();
  const queryClient = useQueryClient();
  // The same for every query: a taller editor is a way of working, not of one query.
  const [height, setHeight] = useStoredSize("visaldb.editor", EDITOR);
  const [answer, setAnswer] = useState<{ response: QueryResponse; took: number }>();

  const schema = useQuery({
    queryKey: ["schema", name, branch],
    queryFn: () => getSchema(name, branch),
  });

  const run = useMutation({
    mutationFn: async (sql: string) => {
      const start = performance.now();
      const response = await runQuery(name, sql, branch, true);
      return { response, took: Math.round(performance.now() - start) };
    },
    onSuccess: (result) => {
      setAnswer(result);
      // It may have changed tables, branches or databases.
      for (const key of ["schema", "tables", "table", "rows", "size", "branches"]) {
        queryClient.invalidateQueries({ queryKey: [key, name] });
      }
      queryClient.invalidateQueries({ queryKey: ["databases"] });
    },
  });

  const start = (sql: string) => {
    if (sql.trim() && !run.isPending) {
      run.mutate(sql);
    }
  };

  return (
    <>
      <div className="relative shrink-0 border-line border-b" style={{ height }}>
        <CodeEditor
          value={tab.text}
          onChange={(text) => dispatch({ type: "setText", id: tab.id, text })}
          onRun={start}
          schema={schema.data ?? NO_SCHEMA}
          dark={dark}
        />
        <ResizeHandle
          label="Resize the editor"
          size={height}
          bounds={EDITOR}
          onChange={setHeight}
        />
      </div>
      <LayoutHeader>
        <Button
          variant="primary"
          size="sm"
          disabled={run.isPending}
          onClick={() => start(tab.text)}
        >
          <Play16Filled />
          Run
        </Button>
        <span className="truncate text-text-muted text-xs">
          {isMac ? "⌘" : "Ctrl"}+Enter runs the selection, or everything
        </span>
      </LayoutHeader>
      <LayoutBody className="p-4">
        {run.isPending && <Loading />}
        {run.isError && <Notice>{run.error.message}</Notice>}
        {answer && !run.isPending && <Results response={answer.response} took={answer.took} />}
        {!answer && !run.isPending && !run.isError && (
          <p className="text-text-muted">What a run gives shows here.</p>
        )}
      </LayoutBody>
    </>
  );
}
