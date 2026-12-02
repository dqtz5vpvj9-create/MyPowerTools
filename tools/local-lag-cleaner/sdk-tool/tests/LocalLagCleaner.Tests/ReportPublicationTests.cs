using LocalLagCleaner.MyPowerTools;

namespace LocalLagCleaner.Tests;

public sealed class ReportPublicationTests
{
    [Fact]
    public async Task Absent_and_replaced_care_records_are_read_as_snapshots()
    {
        var dir = Directory.CreateTempSubdirectory();
        try
        {
            var path = Path.Combine(dir.FullName, "latest-care.json");
            Assert.Empty((await LocalLagCleanerRuntime.ReadLastCareAsync(path))!.AsObject());
            await File.WriteAllTextAsync(path, "{\"generation\":1}");
            var first = await LocalLagCleanerRuntime.ReadLastCareAsync(path);
            var next = path + ".tmp";
            await File.WriteAllTextAsync(next, "{\"generation\":2}");
            File.Move(next, path, true);
            Assert.Equal(1, (int)first!["generation"]!);
            Assert.Equal(2, (int)(await LocalLagCleanerRuntime.ReadLastCareAsync(path))!["generation"]!);
        }
        finally { dir.Delete(true); }
    }

    [Fact]
    public void Locked_consumed_claim_does_not_mask_a_completed_cleanup()
    {
        if (!OperatingSystem.IsWindows()) return;
        var path = Path.GetTempFileName();
        try
        {
            using (File.Open(path, FileMode.Open, FileAccess.Read, FileShare.None))
            {
                CleanupCoordinator.DeleteConsumedClaim(path);
                Assert.True(File.Exists(path));
            }
            CleanupCoordinator.DeleteConsumedClaim(path);
            Assert.False(File.Exists(path));
        }
        finally { File.Delete(path); }
    }

    [Fact]
    public async Task Cancellation_preserves_previous_report_and_equal_timestamps_keep_both_runs()
    {
        var dir = Directory.CreateTempSubdirectory();
        try
        {
            var snapshot = new LagDiagnosticSnapshot(DateTimeOffset.UtcNow, 1, 1, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0, 0, [], [], [], [], [], [], [], []);
            var first = await LagReportWriter.WriteAsync(snapshot, dir.FullName);
            var bytes = await File.ReadAllBytesAsync(first.JsonPath);
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() =>
                LagReportWriter.WriteAsync(snapshot, dir.FullName, new CancellationToken(true)));
            Assert.Equal(bytes, await File.ReadAllBytesAsync(first.JsonPath));
            var second = await LagReportWriter.WriteAsync(snapshot, dir.FullName);
            Assert.NotEqual(first.HistoryJsonPath, second.HistoryJsonPath);
            Assert.Empty(dir.GetFiles("*.tmp", SearchOption.AllDirectories));
        }
        finally { dir.Delete(true); }
    }
}
