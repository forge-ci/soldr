Get-Process | Where-Object { $_.CPU -ne $null } | Select-Object Name,Id,CPU,WorkingSet,Handles | ConvertTo-Json -Compress
