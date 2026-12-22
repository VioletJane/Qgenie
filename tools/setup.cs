// Compiled twice by build-setup.ps1. Only the installer carries the portable ZIP.
using System;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Windows.Forms;
using Microsoft.Win32;
using System.Globalization;
using System.Collections.Generic;

class Setup {
    static readonly Assembly Self = Assembly.GetExecutingAssembly();
    static readonly bool Chinese = CultureInfo.CurrentUICulture.TwoLetterISOLanguageName == "zh";
    static string T(string zh, string en) { return Chinese ? zh : en; }
    const string Remove = "Uninstall-Qgenie.exe";
    const string Key = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\Qgenie";
    static readonly string Root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), @"Programs\Qgenie");
    static readonly string Link = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.Programs), "Qgenie.lnk");

    static void CheckPath(string path) {
        if ((File.Exists(path) || Directory.Exists(path)) && (File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0)
            throw new IOException(T("安装目录含链接，请检查路径。", "Unexpected link in installation path.") + " " + path);
    }

    static void Apply(string root, string link, string key) {
        string exe = Path.Combine(root,"Qgenie.exe"), remover = Path.Combine(root,Remove);
        CheckPath(root);
        CheckPath(link);
        foreach (string file in Payload.Files) {
            string path = root;
            foreach (string part in file.Split('/')) { path = Path.Combine(path,part); CheckPath(path); }
        }
        CheckPath(remover);
        if (File.Exists(exe)) {
            using (File.Open(exe, FileMode.Open, FileAccess.ReadWrite, FileShare.None)) {}
        }
#if REMOVE
        using (var reg = Registry.CurrentUser.OpenSubKey(key)) {
            if (reg == null || !root.Equals(reg.GetValue("InstallLocation")))
                throw new IOException(T("找不到当前用户的安装记录。","No matching installation for this user."));
        }
        foreach (string file in Payload.Files) {
            string path = Path.Combine(root,file);
            if (File.Exists(path)) File.Delete(path);
        }
        File.Delete(link);
        // A running executable can be renamed on the same volume, but not overwritten.
        if (File.Exists(remover)) {
            string temp = Path.Combine(Path.GetTempPath(), "Qgenie-" + Guid.NewGuid() + ".tmp");
            File.Move(remover,temp);
            try { File.Delete(temp); } catch (IOException) {} catch (UnauthorizedAccessException) {}
        }
        Registry.CurrentUser.DeleteSubKey(key,false);
        foreach (string dir in new[]{@"runtime\node","runtime","docs","licenses",""}) {
            try { Directory.Delete(Path.Combine(root,dir),false); } catch (IOException) {} catch (UnauthorizedAccessException) {}
        }
#else
        // Reinstall into retained user data, but never overwrite a portable copy.
        if (!File.Exists(remover)) {
            foreach (string file in Payload.Files)
                if (File.Exists(Path.Combine(root,file)) || File.Exists(link))
                    throw new IOException(T("目标文件或快捷方式已被占用。", "An installation file or shortcut already exists."));
        }
        string stage = root + ".setup-" + Guid.NewGuid();
        Directory.CreateDirectory(stage);
        var changed = new Stack<string>();
        bool committed=false;
        try {
            using (var zip = new ZipArchive(Self.GetManifestResourceStream("portable"))) {
                foreach (string file in Payload.Files) {
                    string dest = Path.Combine(stage,file);
                    Directory.CreateDirectory(Path.GetDirectoryName(dest));
                    using (var input = zip.GetEntry(file).Open())
                    using (var output = File.Create(dest)) input.CopyTo(output);
                }
            }
            using (var input = Self.GetManifestResourceStream("remove"))
            using (var output = File.Create(Path.Combine(stage,Remove))) input.CopyTo(output);
            dynamic shell = Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell"));
            dynamic shortcut = shell.CreateShortcut(Path.Combine(stage,"Start.lnk"));
            shortcut.TargetPath = exe;
            shortcut.WorkingDirectory = root;
            shortcut.Save();
            var files = new List<string>(Payload.Files) {Remove,"Start.lnk"};
            try {
                foreach (string file in files) {
                    string dst = file=="Start.lnk" ? link : Path.Combine(root,file);
                    string src = Path.Combine(stage,file);
                    Directory.CreateDirectory(Path.GetDirectoryName(dst));
                    if (File.Exists(dst)) File.Replace(src,dst,Path.Combine(stage,changed.Count+".old"));
                    else File.Move(src,dst);
                    changed.Push(dst);
                }
                using (var reg = Registry.CurrentUser.CreateSubKey(key)) {
                    reg.SetValue("DisplayName","Qgenie");
                    reg.SetValue("DisplayVersion",Payload.Version);
                    reg.SetValue("InstallLocation",root);
                    reg.SetValue("DisplayIcon",exe);
                    reg.SetValue("UninstallString","\""+remover+"\"");
                    reg.SetValue("NoModify",1);
                    reg.SetValue("NoRepair",1);
                }
                committed=true;
            } catch {
                while (changed.Count>0) {
                    string dst=changed.Pop(), old=Path.Combine(stage,changed.Count+".old");
                    if (File.Exists(old)) File.Replace(old,dst,null);
                    else File.Delete(dst);
                }
                throw;
            }
        } finally {
            if (committed || Directory.GetFiles(stage,"*.old").Length==0)
                Directory.Delete(stage,true);
        }
#endif
    }

    [STAThread]
    static int Main() {
        Application.EnableVisualStyles();
#if REMOVE
        string message=T("卸载 Qgenie？将保留配置、插件、会话和实例。","Uninstall Qgenie? Settings, plugins, sessions and instances will be kept.");
#else
        string message=T("为当前用户安装 Qgenie ","Install Qgenie for this user ") + Payload.Version + "\n\n" + Root
            + T("\n\n需要 WebView2。更新前请先退出 Qgenie。","\n\nRequires WebView2. Quit Qgenie before updating.");
#endif
        if (MessageBox.Show(message,"Qgenie",MessageBoxButtons.OKCancel,MessageBoxIcon.Information)!=DialogResult.OK) return 1;
        try {
#if REMOVE
            if (!String.Equals(Self.Location,Path.Combine(Root,Remove),StringComparison.OrdinalIgnoreCase))
                throw new IOException(T("请从安装目录运行卸载程序。","Run the uninstaller from the installation folder."));
#endif
            Apply(Root,Link,Key);
#if REMOVE
            MessageBox.Show(T("已卸载 Qgenie。","Qgenie has been uninstalled."),"Qgenie");
#else
            MessageBox.Show(T("安装完成。请从开始菜单打开 Qgenie。","Installed. Open Qgenie from the Start menu."),"Qgenie");
#endif
            return 0;
        } catch (Exception e) {
            MessageBox.Show(T("请退出 Qgenie 后重试。\n","Quit Qgenie and retry.\n")+e.Message,"Qgenie",MessageBoxButtons.OK,MessageBoxIcon.Error);
            return 2;
        }
    }
}
