import { Select } from "@cloudflare/kumo/components/select";
import { Tabs } from "@cloudflare/kumo/components/tabs";
import { Text } from "@cloudflare/kumo/components/text";
import { useQuery } from "@tanstack/react-query";
import { Link, Outlet, useLocation, useNavigate, useParams, useSearchParams } from "react-router";
import { getBranches } from "../api";

/** The branch of the pages of a database, in the address so that it is kept between them. */
export function useBranch() {
  const [search] = useSearchParams();
  return search.get("branch") ?? "main";
}

/** A database: its name, the branch, and its pages. */
export function Database() {
  const { name = "" } = useParams();
  const branch = useBranch();
  const [search, setSearch] = useSearchParams();
  const navigate = useNavigate();
  const location = useLocation();
  const branches = useQuery({ queryKey: ["branches", name], queryFn: () => getBranches(name) });
  const items = Object.fromEntries((branches.data ?? []).map((each) => [each.name, each.name]));
  items[branch] = branch;
  const tab = location.pathname.split("/")[3] ?? "tables";

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-2">
          <Link to="/" className="text-kumo-subtle hover:underline">
            Databases
          </Link>
          <Text variant="secondary" as="span">
            /
          </Text>
          <Text variant="heading" size="lg" as="h2">
            {name}
          </Text>
        </div>
        <Select
          aria-label="Branch"
          size="sm"
          className="w-48"
          value={branch}
          items={items}
          onValueChange={(value) => {
            const next = new URLSearchParams(search);
            if (!value || value === "main") {
              next.delete("branch");
            } else {
              next.set("branch", String(value));
            }
            setSearch(next);
          }}
        />
      </div>
      <Tabs
        variant="underline"
        value={tab}
        tabs={[
          { value: "tables", label: "Explorer" },
          { value: "sql", label: "SQL" },
          { value: "branches", label: "Branches" },
        ]}
        onValueChange={(value) => {
          // Only the branch is kept: a page or a view of one table means nothing on another tab.
          const kept = new URLSearchParams();
          const chosen = search.get("branch");
          if (chosen) {
            kept.set("branch", chosen);
          }
          navigate({ pathname: value, search: kept.toString() });
        }}
      />
      <Outlet />
    </div>
  );
}
