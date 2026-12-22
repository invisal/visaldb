import { Button } from "@cloudflare/kumo/components/button";
import { Loader } from "@cloudflare/kumo/components/loader";
import { Text } from "@cloudflare/kumo/components/text";
import { PlayIcon } from "@phosphor-icons/react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { useParams } from "react-router";
import { getSchema, type QueryResponse, runQuery } from "../api";
import { CodeEditor } from "../components/CodeEditor";
import { Results } from "../components/Results";
import { useDark } from "../useDark";
import { useBranch } from "./Database";

const NO_SCHEMA: Record<string, string[]> = {};

/** What was typed for each database, kept in the browser. */
const saved = (database: string) => `visaldb.sql.${database}`;

const isMac = navigator.platform.toLowerCase().includes("mac");

export function Sql() {
  const { name = "" } = useParams();
  const branch = useBranch();
  const dark = useDark();
  const queryClient = useQueryClient();
  const [text, setText] = useState(() => localStorage.getItem(saved(name)) ?? "");
  const [answer, setAnswer] = useState<{ response: QueryResponse; took: number }>();

  // Another database has its own text.
  const shown = useRef(name);
  useEffect(() => {
    if (shown.current !== name) {
      shown.current = name;
      setText(localStorage.getItem(saved(name)) ?? "");
      setAnswer(undefined);
    }
  }, [name]);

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
      queryClient.invalidateQueries({ queryKey: ["schema", name] });
      queryClient.invalidateQueries({ queryKey: ["tables", name] });
      queryClient.invalidateQueries({ queryKey: ["table", name] });
      queryClient.invalidateQueries({ queryKey: ["rows", name] });
      queryClient.invalidateQueries({ queryKey: ["size", name] });
      queryClient.invalidateQueries({ queryKey: ["branches", name] });
      queryClient.invalidateQueries({ queryKey: ["databases"] });
    },
  });

  const change = (value: string) => {
    setText(value);
    localStorage.setItem(saved(name), value);
  };
  const start = (sql: string) => {
    if (sql.trim() && !run.isPending) {
      run.mutate(sql);
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="h-64 overflow-hidden rounded-lg border border-kumo-hairline bg-kumo-base">
        <CodeEditor
          value={text}
          onChange={change}
          onRun={start}
          schema={schema.data ?? NO_SCHEMA}
          dark={dark}
        />
      </div>
      <div className="flex items-center gap-3">
        <Button
          variant="primary"
          icon={<PlayIcon weight="fill" />}
          loading={run.isPending}
          onClick={() => start(text)}
        >
          Run
        </Button>
        <Text variant="secondary" size="sm" as="span">
          {isMac ? "⌘" : "Ctrl"}+Enter runs the selection, or everything
        </Text>
      </div>
      {run.isPending && <Loader />}
      {run.isError && <Text variant="error">{run.error.message}</Text>}
      {answer && !run.isPending && <Results response={answer.response} took={answer.took} />}
    </div>
  );
}
