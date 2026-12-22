import { DropdownMenu } from "@cloudflare/kumo/components/dropdown";
import {
  CaretDownIcon,
  DatabaseIcon,
  DesktopIcon,
  MoonIcon,
  SignOutIcon,
  SunIcon,
} from "@phosphor-icons/react";
import { setTheme, type Theme, useTheme } from "../theme";

const themes = {
  system: { label: "System", icon: DesktopIcon },
  light: { label: "Light", icon: SunIcon },
  dark: { label: "Dark", icon: MoonIcon },
} satisfies Record<Theme, unknown>;

/** The name of the app, which opens the theme, and logging out if the server has users. */
export function AppMenu({ onLogout }: { onLogout: (() => void) | null }) {
  const theme = useTheme();
  return (
    <DropdownMenu>
      <DropdownMenu.Trigger
        render={
          <button
            type="button"
            className="-mx-2 flex items-center gap-2 rounded-md px-2 py-1 font-medium hover:bg-kumo-tint"
          />
        }
      >
        <DatabaseIcon size={20} weight="duotone" />
        VisalDB
        <CaretDownIcon size={12} className="text-kumo-subtle" />
      </DropdownMenu.Trigger>
      <DropdownMenu.Content align="start">
        <DropdownMenu.Group>
          <DropdownMenu.Label>Theme</DropdownMenu.Label>
          <DropdownMenu.RadioGroup
            value={theme}
            onValueChange={(value) => setTheme(value as Theme)}
          >
            {(Object.keys(themes) as Theme[]).map((each) => {
              const Icon = themes[each].icon;
              return (
                <DropdownMenu.RadioItem key={each} value={each} icon={<Icon />}>
                  {themes[each].label}
                  <DropdownMenu.RadioItemIndicator />
                </DropdownMenu.RadioItem>
              );
            })}
          </DropdownMenu.RadioGroup>
        </DropdownMenu.Group>
        {onLogout && (
          <>
            <DropdownMenu.Separator />
            <DropdownMenu.Item icon={<SignOutIcon />} onClick={onLogout}>
              Log out
            </DropdownMenu.Item>
          </>
        )}
      </DropdownMenu.Content>
    </DropdownMenu>
  );
}
