import { Button } from "@cloudflare/kumo/components/button";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { PlayIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useParams } from "react-router";
import { getSchema, type QueryResponse, runQuery } from "../api";
import { useBranch } from "../branch";
import { CodeEditor } from "../components/CodeEditor";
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
      const response = await runQuery(name, sql, branch);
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
    <div className="flex h-full min-h-0 flex-col">
      <div
        className="relative shrink-0 border-kumo-hairline border-b bg-kumo-base"
        style={{ height }}
      >
        <CodeEditor
          value={tab.text}
          onChange={(text) => dispatch({ type: "setText", id: tab.id, text })}
          onRun={start}
          schema={schema.data ?? NO_SCHEMA}
          dark={dark}
        />
        <ResizeHandle
          axis="y"
          label="Resize the editor"
          size={height}
          bounds={EDITOR}
          onChange={setHeight}
        />
      </div>
      <div className="flex shrink-0 items-center gap-3 border-kumo-hairline border-b px-4 py-2">
        <Button
          variant="primary"
          size="sm"
          icon={<PlayIcon weight="fill" />}
          loading={run.isPending}
          onClick={() => start(tab.text)}
        >
          Run
        </Button>
        <Text variant="secondary" size="sm" as="span">
          {isMac ? "⌘" : "Ctrl"}+Enter runs the selection, or everything
        </Text>
      </div>
      <div className="min-h-0 flex-1 overflow-auto p-4">
        {run.isPending && <Loader />}
        {run.isError && <Text variant="error">{run.error.message}</Text>}
        {answer && !run.isPending && <Results response={answer.response} took={answer.took} />}
        {!answer && !run.isPending && !run.isError && (
          <Text variant="secondary">What a run gives shows here.</Text>
        )}
      </div>
    </div>
  );
}
