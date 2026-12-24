import java.awt.BorderLayout;
import java.awt.GridLayout;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.Path;
import javax.swing.*;
import javax.swing.event.DocumentEvent;
import javax.swing.event.DocumentListener;
import javax.swing.tree.DefaultMutableTreeNode;

public final class JavaAccessibility {
    public static void main(String[] args) {
        SwingUtilities.invokeLater(() -> create(Path.of(args[0]), args[1]));
    }

    private static void create(Path state, String title) {
        JFrame frame = new JFrame(title);
        frame.setDefaultCloseOperation(JFrame.EXIT_ON_CLOSE);
        JTextField field = new JTextField("initial", 12);
        field.getAccessibleContext().setAccessibleName("Project name");
        JButton button = new JButton("Apply name");
        JLabel applied = new JLabel("Nothing applied");
        JLabel menuResult = new JLabel("Nothing saved");
        JTabbedPane tabs = new JTabbedPane();
        JPanel main = new JPanel();
        main.add(field);
        main.add(button);
        main.add(applied);
        main.add(menuResult);
        tabs.addTab("Overview", main);

        JTable table = new JTable(new String[][]{{"Copper"}, {"Silver"}}, new String[]{"Material"});
        table.getAccessibleContext().setAccessibleName("Materials");
        DefaultMutableTreeNode root = new DefaultMutableTreeNode("Parts");
        root.add(new DefaultMutableTreeNode("Handle"));
        root.add(new DefaultMutableTreeNode("Cover"));
        JTree tree = new JTree(root);
        tree.getAccessibleContext().setAccessibleName("Component tree");
        JPanel details = new JPanel(new GridLayout(1, 2));
        details.add(new JScrollPane(table));
        details.add(new JScrollPane(tree));
        tabs.addTab("Details", details);

        JMenu file = new JMenu("File");
        JMenuItem save = new JMenuItem("Save item");
        file.add(save);
        JMenuBar menu = new JMenuBar();
        menu.add(file);
        frame.setJMenuBar(menu);
        frame.add(tabs, BorderLayout.CENTER);

        Runnable snapshot = () -> {
            try {
                Files.writeString(state, String.join("\n", field.getText(), applied.getText(),
                        menuResult.getText(), Integer.toString(tabs.getSelectedIndex()),
                        Integer.toString(table.getSelectedRow()), String.valueOf(tree.getLastSelectedPathComponent()),
                        System.getProperty("java.library.path")));
            } catch (IOException error) {
                throw new UncheckedIOException(error);
            }
        };
        field.getDocument().addDocumentListener(new DocumentListener() {
            public void insertUpdate(DocumentEvent event) { snapshot.run(); }
            public void removeUpdate(DocumentEvent event) { snapshot.run(); }
            public void changedUpdate(DocumentEvent event) { snapshot.run(); }
        });
        button.addActionListener(event -> { applied.setText(field.getText()); snapshot.run(); });
        save.addActionListener(event -> { menuResult.setText("Saved"); snapshot.run(); });
        tabs.addChangeListener(event -> snapshot.run());
        table.getSelectionModel().addListSelectionListener(event -> snapshot.run());
        tree.addTreeSelectionListener(event -> snapshot.run());
        frame.setSize(500, 260);
        frame.setVisible(true);
        snapshot.run();
    }
}
