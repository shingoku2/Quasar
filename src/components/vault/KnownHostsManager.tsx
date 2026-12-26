import React, { useState, useCallback, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Shield, Trash2, Search, AlertTriangle, CheckCircle, XCircle, HelpCircle } from 'lucide-react';
import { getErrorMessage, isUserCancelled } from '../../lib/utils';
import { useOnViewShown } from '../../hooks/useViewVisibility';

/**
 * `SshHostKey` as the backend serializes it (vault/ssh_keys.rs). Timestamps are Unix
 * seconds; this used to read `first_seen`/`last_seen` ISO strings, which don't exist, so
 * every date rendered as "Invalid Date" (FE-006).
 */
interface KnownHost {
  id: string;
  host: string;
  port: number;
  key_type: string;
  fingerprint: string;
  trust_status: string;
  first_seen_at: number;
  last_seen_at: number;
}

const formatUnixSeconds = (secs: number): string => new Date(secs * 1000).toLocaleString();

const KnownHostsManager: React.FC = () => {
  const [hosts, setHosts] = useState<KnownHost[]>([]);
  const [searchQuery, setSearchQuery] = useState('');
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState('');
  const requestIdRef = useRef(0);

  const loadHosts = useCallback(async () => {
    const requestId = ++requestIdRef.current;
    setIsLoading(true);
    setError('');
    try {
      const knownHosts = await invoke<KnownHost[]>('get_known_ssh_hosts');
      if (requestIdRef.current !== requestId) return;
      setHosts(knownHosts);
    } catch (err) {
      if (requestIdRef.current !== requestId) return;
      setError(getErrorMessage(err, 'Failed to load known hosts'));
    } finally {
      if (requestIdRef.current === requestId) {
        setIsLoading(false);
      }
    }
  }, []);

  useOnViewShown(loadHosts);

  // The backend asks for confirmation in a native dialog (a webview prompt could be
  // bypassed by a compromised webview), so there's no confirm() here.
  const handleRemove = async (host: string, port: number) => {
    try {
      await invoke('remove_ssh_host_key', { host, port });
      await loadHosts();
    } catch (err) {
      if (!isUserCancelled(err)) setError(getErrorMessage(err, 'Failed to remove host key'));
    }
  };

  const handleUpdateTrust = async (host: string, port: number, trustStatus: string) => {
    try {
      await invoke('update_ssh_host_trust', { host, port, trustStatus });
      await loadHosts();
    } catch (err) {
      if (!isUserCancelled(err)) setError(getErrorMessage(err, 'Failed to update trust status'));
    }
  };

  const filteredHosts = React.useMemo(() => {
    const query = searchQuery.toLowerCase();
    return hosts.filter(h =>
      h.host.toLowerCase().includes(query) ||
      h.fingerprint.toLowerCase().includes(query)
    );
  }, [hosts, searchQuery]);

  const getTrustIcon = (status: string) => {
    switch (status.toLowerCase()) {
      case 'trusted':
        return <CheckCircle className="h-4 w-4 text-success" />;
      case 'rejected':
        return <XCircle className="h-4 w-4 text-alert" />;
      case 'changed':
        return <AlertTriangle className="h-4 w-4 text-warning" />;
      default:
        return <HelpCircle className="h-4 w-4 text-gray-500" />;
    }
  };

  const getTrustColor = (status: string) => {
    switch (status.toLowerCase()) {
      case 'trusted':
        return 'text-success';
      case 'rejected':
        return 'text-alert';
      case 'changed':
        return 'text-warning';
      default:
        return 'text-gray-500';
    }
  };

  return (
    <div className="flex flex-col h-full bg-bg-root">
      <div className="p-6 border-b border-gray-800">
        <div className="flex justify-between items-center mb-4">
          <div className="flex items-center space-x-2">
            <Shield className="h-5 w-5 text-accent" />
            <h1 className="text-xl font-bold text-white">Known SSH Hosts</h1>
          </div>
          <div className="text-sm text-gray-500">
            {hosts.length} {hosts.length === 1 ? 'host' : 'hosts'}
          </div>
        </div>

        <div className="relative">
          <Search className="absolute left-3 top-1/2 -translate-y-1/2 h-4 w-4 text-gray-500" />
          <input
            type="text"
            placeholder="Search by host or fingerprint..."
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            className="w-full bg-bg-sidebar border border-gray-700 rounded-lg pl-10 pr-4 py-2 text-white focus:outline-none focus:border-accent focus:ring-1 focus:ring-accent transition-all placeholder:text-gray-600"
          />
        </div>
      </div>

      {error && (
        <div className="mx-6 mt-4 bg-alert/10 border border-alert/30 rounded-lg px-4 py-3 text-alert text-sm">
          {error}
        </div>
      )}

      <div className="flex-1 overflow-auto p-6">
        {isLoading ? (
          <div className="text-center text-gray-500 py-12">Loading known hosts...</div>
        ) : filteredHosts.length === 0 ? (
          <div className="text-center text-gray-500 py-12">
            <Shield className="h-12 w-12 mx-auto mb-4 opacity-50" />
            <p>{searchQuery ? 'No matching hosts found' : 'No known hosts yet'}</p>
            <p className="text-sm mt-2">Host keys will be saved when you connect to SSH servers</p>
          </div>
        ) : (
          <div className="space-y-3">
            {filteredHosts.map((host) => (
              <div
                key={host.id}
                className="bg-bg-sidebar border border-gray-700 rounded-lg p-4 hover:border-accent/50 transition-all"
              >
                <div className="flex justify-between items-start mb-3">
                  <div className="flex-1 min-w-0">
                    <div className="flex items-center space-x-2 mb-1">
                      <h3 className="text-white font-bold font-mono truncate">
                        {host.host}:{host.port}
                      </h3>
                      <span className="text-xs font-mono uppercase px-2 py-0.5 rounded bg-accent/10 text-accent">
                        {host.key_type}
                      </span>
                    </div>
                    <div className="flex items-center space-x-2">
                      {getTrustIcon(host.trust_status)}
                      <span className={`text-xs font-medium uppercase ${getTrustColor(host.trust_status)}`}>
                        {host.trust_status}
                      </span>
                    </div>
                  </div>
                  <button
                    onClick={() => handleRemove(host.host, host.port)}
                    className="text-gray-400 hover:text-alert transition-colors p-2"
                    title="Remove host key"
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </div>

                <div className="space-y-2">
                  <div>
                    <div className="block text-xs font-medium text-gray-500 mb-1">Fingerprint</div>
                    <p className="text-gray-300 font-mono text-xs bg-bg-root border border-gray-700 rounded px-3 py-2 break-all">
                      {host.fingerprint}
                    </p>
                  </div>

                  <div className="grid grid-cols-2 gap-4 text-xs">
                    <div>
                      <div className="block text-gray-500 mb-1">First Seen</div>
                      <p className="text-gray-300">{formatUnixSeconds(host.first_seen_at)}</p>
                    </div>
                    {host.last_seen_at > 0 && (
                      <div>
                        <div className="block text-gray-500 mb-1">Last Seen</div>
                        <p className="text-gray-300">{formatUnixSeconds(host.last_seen_at)}</p>
                      </div>
                    )}
                  </div>

                  {host.trust_status.toLowerCase() !== 'trusted' && (
                    <div className="pt-2 border-t border-gray-800 flex space-x-2">
                      <button
                        onClick={() => handleUpdateTrust(host.host, host.port, 'trusted')}
                        className="flex-1 bg-success/10 border border-success/30 hover:bg-success/20 text-success py-2 rounded-lg text-xs font-medium transition-all"
                      >
                        Mark as Trusted
                      </button>
                      {host.trust_status.toLowerCase() !== 'rejected' && (
                        <button
                          onClick={() => handleUpdateTrust(host.host, host.port, 'rejected')}
                          className="flex-1 bg-alert/10 border border-alert/30 hover:bg-alert/20 text-alert py-2 rounded-lg text-xs font-medium transition-all"
                        >
                          Mark as Rejected
                        </button>
                      )}
                    </div>
                  )}
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
};

export default KnownHostsManager;
