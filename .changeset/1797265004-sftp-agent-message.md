---
default: patch
---

Signing in to an SFTP server with the password left empty tries your SSH agent's keys, and says clearly when there was no key or the server took none (#1628)

<!-- zh-TW -->
SFTP 登入時密碼留空會嘗試 SSH 代理程式中的金鑰；沒有金鑰或伺服器都不接受時，會明確說明 (#1628)

<!-- zh-CN -->
SFTP 登录时密码留空会尝试 SSH 代理中的密钥；没有密钥或服务器都不接受时，会明确说明 (#1628)
