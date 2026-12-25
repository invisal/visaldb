import { useQuery } from "@tanstack/react-query";
import { getDatabases } from "../api";
import { Notice } from "./Notice";

/** The list of databases. The pages that show it share the answer. */
export const useDatabases = () =>
  useQuery({ queryKey: ["databases"], queryFn: getDatabases, refetchInterval: 5000 });

/** What someone has to look at, as commits are at risk, or not possible. */
export function Problems() {
  const databases = useDatabases();
  return (
    <>
      {/* The list from before stays while the server does not answer, so this says so. */}
      {databases.isError && <Notice>{databases.error.message}</Notice>}
      {databases.data?.databases
        .filter((database) => database.taken_over || database.problem)
        .map(({ name, taken_over, problem }) => (
          <Notice key={name} title={name}>
            {taken_over
              ? "Another server has opened this database, so this one no longer serves it."
              : `Storage has not worked since ${new Date(problem?.since ?? 0).toLocaleString()}: ${problem?.reason}`}
          </Notice>
        ))}
    </>
  );
}
