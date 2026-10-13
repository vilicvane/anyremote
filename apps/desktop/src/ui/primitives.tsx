import * as Tooltip from '@radix-ui/react-tooltip';
import { useState, type ButtonHTMLAttributes, type ReactNode } from 'react';
import type { RemoteApplication } from '../domain/model';

export function AppIcon({ application }: { application: RemoteApplication }) {
  return (
    <ApplicationIcon
      key={`${application.id}:${application.iconUrl ?? ''}`}
      application={application}
    />
  );
}

function ApplicationIcon({ application }: { application: RemoteApplication }) {
  const [failed, setFailed] = useState(false);
  const source = failed ? null : application.iconUrl;

  return (
    <img
      className="app-icon"
      src={source ?? `/app-icons/${application.kind}.svg`}
      alt=""
      width={36}
      height={36}
      draggable={false}
      onError={source ? () => setFailed(true) : undefined}
    />
  );
}

export function IconButton({
  label,
  children,
  className = '',
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  label: string;
  children: ReactNode;
}) {
  return (
    <Tooltip.Root>
      <Tooltip.Trigger asChild>
        <button
          type="button"
          className={`icon-button ${className}`}
          aria-label={label}
          {...props}
        >
          {children}
        </button>
      </Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content className="tooltip" sideOffset={7}>
          {label}
          <Tooltip.Arrow />
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  );
}

export function Brand() {
  return (
    <div className="brand">
      <img src="/mark.svg" alt="" width="26" height="26" />
      <span>AnyRemote</span>
    </div>
  );
}
