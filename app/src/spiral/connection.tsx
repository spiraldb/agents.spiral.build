import { useAuth } from "@spiraldb/react/spiral";
import { connect, type ConnectedClient } from "@spiraldb/sdk";
import { createContext, useContext, useEffect, useState, type ReactNode } from "react";

import { config } from "../config.ts";

type ConnectionValue = { client: ConnectedClient } | { client: undefined; error?: unknown };

const ConnectionContext = createContext<ConnectionValue>({ client: undefined });

/** Opens one hosted ScanDAL connection for the signed-in user and closes it on unmount. */
export function ConnectionProvider({ children }: { children: ReactNode }) {
  const { getAccessToken } = useAuth();
  const [value, setValue] = useState<ConnectionValue>({ client: undefined });

  useEffect(() => {
    let closed = false;
    let opened: ConnectedClient | undefined;
    connect({
      apiUrl: config.apiUrl,
      token: getAccessToken,
      scandal: { type: "remote", url: config.scandalUrl, authUrl: config.authUrl },
      // The default cookie transport needs a cross-site partitioned cookie, which this browser
      // did not send (ScanDAL answered 401). The bearer header needs no cookie; this app reads no
      // native media, the one thing only cookies support.
      transport: "bearer",
    }).then(
      (client) => {
        if (closed) {
          void client.close();
          return;
        }
        opened = client;
        setValue({ client });
      },
      (error: unknown) => !closed && setValue({ client: undefined, error }),
    );
    return () => {
      closed = true;
      void opened?.close();
    };
  }, [getAccessToken]);

  return <ConnectionContext.Provider value={value}>{children}</ConnectionContext.Provider>;
}

export function useConnectionValue(): ConnectionValue {
  return useContext(ConnectionContext);
}
