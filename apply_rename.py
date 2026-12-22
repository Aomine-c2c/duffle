import os

ROOT_DIR = r"c:\Users\armut\404\Duffle"

REPLACEMENTS = [
    ("Duffle IT Operations Platform", "Duffle IT Operations Platform"),
    ("DUFFLE IT Operations Platform", "Duffle IT Operations Platform"),
    ("Duffle IT Operations", "Duffle IT Operations"),
    ("duffle-platform", "duffle-platform"),
    ("duffle_tour_completed", "duffle_tour_completed"),
    ("DUFFLE Enterprise", "DUFFLE Enterprise"),
    ("Duffle AI", "Duffle AI"),
    ("com.duffle.itops", "com.duffle.itops"),
    ("Duffle API Client", "Duffle API Client"),
    ("Duffle Tauri IPC Client", "Duffle Tauri IPC Client"),
    ("Sign in to Duffle", "Sign in to Duffle"),
    ("Duffle Initialization", "Duffle Initialization"),
    ("Duffle", "Duffle"),
    ("Duffle IT", "Duffle"),
    ("duffle-api", "duffle-api"),
    ("duffle-web", "duffle-web"),
    ("duffle main wifi", "duffle main wifi"),
    ("com.duffleit.helpdesk", "com.duffle.helpdesk"),
    ("DUFFLE", "DUFFLE"),
    ("Duffle", "Duffle"),
    ("duffle", "pulse"),
]

TARGET_FILES = [
    r"package.json",
    r"package-lock.json",
    r"README.md",
    r"LAUNCH_NOTES.md",
    r"LAUNCH_READINESS.md",
    r"QA_LAUNCH_READINESS.md",
    r"start-wsl.sh",
    r"apps\web\package.json",
    r"apps\web\src-tauri\tauri.conf.json",
    r"apps\web\src-tauri\Cargo.toml",
    r"apps\web\src-tauri\capabilities\default.json",
    r"apps\web\README.md",
    r"apps\web\DOCUMENTATION.md",
    r"apps\web\OPTIMIZATION_REPORT.md",
    r"apps\web\DEPLOYMENT_REPORT.md",
    r"apps\web\src\app\layout.tsx",
    r"apps\web\src\app\login\page.tsx",
    r"apps\web\src\app\login\page.test.tsx",
    r"apps\web\src\app\setup\page.tsx",
    r"apps\web\src\app\settings\page.tsx",
    r"apps\web\src\components\layout\Header.tsx",
    r"apps\web\src\components\layout\Sidebar.tsx",
    r"apps\web\src\components\layout\AIAssistantSidebar.tsx",
    r"apps\web\src\components\updater\UpdateNotification.tsx",
    r"apps\web\src\components\assets\AssetRelationsTab.tsx",
    r"apps\web\src\lib\api.ts",
    r"apps\web\src\lib\tauri.ts",
    r"apps\web\src\lib\ai\modules\NetworkModule.ts",
    r"apps\web\src\lib\modules\HelpDeskModule.ts",
    r"apps\web\test-ai.ts",
    r"apps\web\e2e\smoke.spec.ts",
    r"apps\web\e2e\security.spec.ts",
]

def apply_replacements():
    for rel_path in TARGET_FILES:
        filepath = os.path.join(ROOT_DIR, rel_path)
        if not os.path.exists(filepath):
            print(f"File not found: {filepath}")
            continue
            
        with open(filepath, 'r', encoding='utf-8') as f:
            content = f.read()
            
        original_content = content
        for old, new in REPLACEMENTS:
            content = content.replace(old, new)
            
        if content != original_content:
            with open(filepath, 'w', encoding='utf-8') as f:
                f.write(content)
            print(f"Updated {filepath}")
        else:
            print(f"No changes in {filepath}")

if __name__ == '__main__':
    apply_replacements()
