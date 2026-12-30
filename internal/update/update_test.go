package update

import "testing"

func TestFatalSyncStderr(t *testing.T) {
	cases := []struct {
		name      string
		stderr    string
		wantFatal bool
	}{
		{
			name:      "empty stderr",
			stderr:    "",
			wantFatal: false,
		},
		{
			name:      "transient per-mirror 503 failover only",
			stderr:    "error: failed retrieving file 'extra.db' from 127.0.0.1:18083 : The requested URL returned error: 503\n",
			wantFatal: false,
		},
		{
			name:      "missing required signature",
			stderr:    "error: extra: missing required signature\n",
			wantFatal: true,
		},
		{
			name: "failover followed by fatal GPG error",
			stderr: "error: failed retrieving file 'extra.db' from 127.0.0.1:18083 : The requested URL returned error: 503\n" +
				"error: GPGME error: No data\n",
			wantFatal: true,
		},
		{
			name:      "failed to synchronize all databases",
			stderr:    "error: failed to synchronize all databases (unable to lock database)\n",
			wantFatal: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := fatalSyncStderr(tc.stderr)
			if (got != "") != tc.wantFatal {
				t.Fatalf("fatalSyncStderr(%q) = %q, wantFatal=%v", tc.stderr, got, tc.wantFatal)
			}
		})
	}
}
