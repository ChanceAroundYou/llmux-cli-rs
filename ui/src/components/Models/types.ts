export type SuspensionInfo = {
  suspended: boolean;
  failures: number;
  remaining_secs: number;
  last_error?: string | null;
};

export type ModelHealthResult = {
  success: boolean;
  latency?: number;
  error?: string;
  loading?: boolean;
  lastChecked?: string;
  limitsCache?: any;
  limitsUpdatedAt?: string;
  via?: string | null;
  supported?: string[];
  unsupported?: string[];
  historical?: boolean;
  protocolSources?: Record<string, 'traffic' | 'probe'>;
  suspension?: SuspensionInfo | null;
};
