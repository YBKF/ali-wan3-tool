cargo build --release
Remove-Item -Path ".\target\release\阿里云视频生成工具.exe" -Force
Copy-Item -Path ".\target\release\ali-wan3-tool.exe" -Destination ".\target\release\阿里云视频生成工具.exe" -Force