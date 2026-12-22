import { useSearchParams } from "react-router";

/** The branch of the pages of a database, in the address so that it is kept on a reload. */
export function useBranch() {
  const [search] = useSearchParams();
  return search.get("branch") ?? "main";
}
